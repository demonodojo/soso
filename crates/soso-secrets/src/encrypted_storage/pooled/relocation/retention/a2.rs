//! Offline encrypted rollback coordinator adapter for A2 format-4.
//! It certifies the retained kernel bytes, binds the A2 identity and ESP
//! to the NV receipt, and gates recovery on an exact authenticated root.
//! No EFI writes, firmware selection, live mount or production caller.
use super::*;
use soso_update_core::{txn::{TxnId,TxnState,bootrec::{BoundBootRecord,Decision},
    journal::{Journal as A2Journal,Contenido,Medidor},kernel_pair::{self,Phase}},sha256};

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum Recovery{
    RootNotPublished,
    RestoreKernel{root:RootPin},
    OldPairVerified{root:RootPin},
}

/// Construct only from current durable A2 evidence, with the ESP identity
/// supplied by the independently trusted device lease. The caller must
/// keep that lease, the root/receipt leases and all consumers quiesced.
/// CRC alone is not authorization: the resulting commitment must match
/// the separately authenticated rollback request.
pub struct Binding{
    id:TxnId,
    kernel:Contenido,
    commitment:[u8;32],
    phase:Phase,
    state:TxnState,
}

fn verify_image(expected:&Contenido,mut read:impl FnMut(u64,&mut [u8])->Result<(),Error>)
    ->Result<(),Error>{
    // ESP slots may be padded. Hash exactly the declared image length,
    // from the independently pinned file/range; never hash padding as code.
    let mut meter=Medidor::default();
    let mut offset=0;
    let mut scratch=[0u8;BLOCK_SIZE];
    while offset<expected.size{
        let n=(expected.size-offset).min(BLOCK_SIZE as u64) as usize;
        scratch[..n].fill(0);
        read(offset,&mut scratch[..n])?;
        meter.tramo(&scratch[..n]);offset+=n as u64;
    }
    if meter.fin()!=*expected{return Err(Error::Authentication);}
    Ok(())
}

impl Binding{
    pub fn from_durable(boot:&[u8],copies:[Option<&[u8]>;2],pair_image:&[u8],
        manifest:&[u8],release_metadata:&[u8],transaction_metadata:&[u8],
        esp_identity:[u8;32],expected_release:[u8;32],
        read_retained:impl FnMut(u64,&mut [u8])->Result<(),Error>)->Result<Self,Error>{
        let bound=BoundBootRecord::pick(boot).map_err(|_|Error::Authentication)?;
        let decision=bound.decision();
        let j=A2Journal::pick_native(copies).map_err(|_|Error::Authentication)?;
        let pair=kernel_pair::pick(pair_image).map_err(|_|Error::Authentication)?;
        pair.validate_for(&bound).map_err(|_|Error::Authentication)?;
        if esp_identity==[0;32] || expected_release==[0;32] ||
            decision.decision!=Decision::Revertir ||
            !matches!(j.estado,TxnState::Revirtiendo|TxnState::Revertido) ||
            !matches!(pair.phase,Phase::Reverting|Phase::Restored) ||
            j.kernel_anterior.as_ref()!=Some(&pair.old_kernel) ||
            j.kernel_nuevo.as_ref()!=Some(&pair.new_kernel) ||
            sha256(manifest)!=decision.id.0 ||
            sha256(release_metadata)!=expected_release ||
            bound.release_metadata_digest()!=expected_release{
            return Err(Error::Authentication);
        }
        bound.verify_inventory(&j,transaction_metadata).map_err(|_|Error::Authentication)?;
        verify_image(&pair.old_kernel,read_retained)?;
        // Stable across Reverting -> Restored and journal progress.
        // Include both images, exact inventory, publisher and ESP identity;
        // never bind only the release label or a mutable sequence counter.
        use sha2::{Digest,Sha256};
        let mut h=Sha256::new();
        h.update(b"soso A2 retained kernel pair v1\0");
        h.update(esp_identity);h.update(decision.id.0);
        h.update(bound.release_metadata_digest());h.update(bound.transaction_metadata_digest());
        for image in [&pair.old_kernel,&pair.new_kernel]{
            h.update(image.size.to_le_bytes());h.update(image.hash.as_bytes());
        }
        Ok(Self{id:decision.id,kernel:pair.old_kernel,commitment:h.finalize().into(),
            phase:pair.phase,state:j.estado})
    }
    pub fn commitment(&self)->[u8;32]{self.commitment}
    pub fn authorize(&self,retained:RetainedRoot,config:Config,live:RootPin,
        receipt_binding:[u8;32])->Result<[u8;32],Error>{
        if retained.anchor.transaction!=self.id.0{return Err(Error::Authentication);}
        retained.recorded_restore_commitment(config,live,self.commitment,receipt_binding)
    }
}

impl<N:NvDigest,S:Slots> Retention<'_,N,S>{
    pub fn restore_a2<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,R:NvDigest,U:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,authority:&mut A,key:&DataKey,
        journal:&mut nv_checkpoint::Journal<'_,R,U>,initial:[u8;32],expected:RootPin,
        binding:&Binding,authorized:[u8;32])->Result<RestoreReceipt,Error>{
        if self.transaction!=binding.id.0 || binding.state!=TxnState::Revirtiendo{
            self.fenced=true;reloc.fenced=true;return Err(Error::Authentication);
        }
        self.restore_recorded(reloc,pool,authority,key,journal,initial,expected,binding.commitment,authorized)
    }
    /// Reopen all authorities after any ambiguous write. If the root was
    /// published but the kernel is still reverting, only return a request
    /// to finish kernel recovery. Reverted is NOT safe until the installed
    /// image is freshly measured and both A2 records have reached their
    /// restored states. This does not publish the terminal EFI decision.
    pub fn recover_a2<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,R:NvDigest,U:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,authority:&mut A,key:&DataKey,
        journal:&mut nv_checkpoint::Journal<'_,R,U>,expected:RootPin,binding:&Binding,
        authorized:[u8;32],read_installed:impl FnMut(u64,&mut [u8])->Result<(),Error>)
        ->Result<Recovery,Error>{
        let result=(||{
            if self.transaction!=binding.id.0{return Err(Error::Authentication);}
            match self.recover_recorded(reloc,pool,authority,key,journal,expected,binding.commitment,authorized)?{
                RestoreOutcome::NotPublished(_)=>Ok(Recovery::RootNotPublished),
                RestoreOutcome::Published(r)=>{
                    if binding.phase!=Phase::Restored{return Ok(Recovery::RestoreKernel{root:r.successor});}
                    // Even a durable Restored phase does not prove that the
                    // installed bytes survived or belong to this ESP.
                    verify_image(&binding.kernel,read_installed)?;
                    if binding.state!=TxnState::Revertido{
                        return Err(Error::Authentication);
                    }
                    if authority.current()?!=r.successor{return Err(Error::Authentication);}
                    Ok(Recovery::OldPairVerified{root:r.successor})
                }
            }
        })();if result.is_err(){self.fenced=true;reloc.fenced=true;}result
    }
}
