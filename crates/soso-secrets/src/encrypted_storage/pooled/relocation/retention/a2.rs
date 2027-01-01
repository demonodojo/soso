//! Offline encrypted rollback coordinator adapter for A2 format-4.
//! It certifies the retained kernel bytes, binds the A2 identity and ESP
//! to the NV receipt, and gates recovery on an exact authenticated root.
//! No EFI writes, firmware selection, live mount or production caller.
use super::*;
pub mod coordinator;
use soso_update_core::{txn::{TxnId,TxnState,bootrec::{BoundBootRecord,Decision},
    journal::{Journal as A2Journal,Contenido,Medidor},kernel_pair::{self,Phase}},sha256};

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum Recovery{
    RootNotPublished,
    RestoreKernel{root:RootPin},
    FinishJournal{root:RootPin},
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
    release:[u8;32],
    terminal:Option<[u8;32]>,
    bound:BoundBootRecord,
    journal:A2Journal,
    pair:kernel_pair::Record,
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
            !(decision.decision==Decision::Revertir || (decision.decision==Decision::Revertido &&
                j.estado==TxnState::Revertido && pair.phase==Phase::Restored)) ||
            !matches!(j.estado,TxnState::Revirtiendo|TxnState::Revertido) ||
            !matches!(pair.phase,Phase::Reverting|Phase::Restored) ||
            j.kernel_anterior.as_ref()!=Some(&pair.old_kernel) ||
            j.kernel_nuevo.as_ref()!=Some(&pair.new_kernel) ||
            sha256(release_metadata)!=expected_release ||
            bound.release_metadata_digest()!=expected_release{
            return Err(Error::Authentication);
        }
        bound.verify_inventory(&j,transaction_metadata).map_err(|_|Error::Authentication)?
            .verify_manifest(manifest).map_err(|_|Error::Authentication)?;
        verify_image(&pair.old_kernel,read_retained)?;
        // Stable across Reverting -> Restored and journal progress.
        // Include both images, exact inventory, publisher and ESP identity;
        // never bind only the release label or a mutable sequence counter.
        use sha2::{Digest,Sha256};
        let mut h=Sha256::new();
        h.update(b"soso A2 retained kernel pair v1\0");
        h.update(esp_identity);h.update(decision.id.0);
        h.update(bound.release_metadata_digest());h.update(bound.transaction_metadata_digest());
        let floor=decision.version_minima.as_ref().ok_or(Error::Authentication)?;
        h.update((floor.len() as u64).to_le_bytes());h.update(floor.as_bytes());
        for image in [&pair.old_kernel,&pair.new_kernel]{
            h.update(image.size.to_le_bytes());h.update(image.hash.as_bytes());
        }
        let commitment=h.finalize().into();
        let terminal=if decision.decision==Decision::Revertido{
            let mut h=Sha256::new();
            h.update(b"soso A2 selected terminal reversal v1\0");
            h.update(commitment);
            h.update(sha256(&bound.format().map_err(|_|Error::Authentication)?));
            h.update(sha256(&j.format()));
            h.update(sha256(&pair.format_slot().map_err(|_|Error::Authentication)?));
            Some(h.finalize().into())
        }else{None};
        Ok(Self{id:decision.id,kernel:pair.old_kernel.clone(),commitment,
            phase:pair.phase,state:j.estado,release:expected_release,terminal,bound,journal:j,pair})
    }
    pub fn commitment(&self)->[u8;32]{self.commitment}
    pub(crate) fn release_digest(&self)->[u8;32]{self.release}
    pub(crate) fn transaction_id(&self)->[u8;32]{self.id.0}
    /// Only a reversal directly from Armado or Probando is admitted
    /// by the pending prepared inventory. A later reversal of an
    /// already closed Confirmado transaction requires another policy.
    pub(in crate::encrypted_storage::pooled::relocation) fn prepared_arm(
        &self,approved:[u8;32])->Result<BoundBootRecord,Error>{
        let selected=self.bound.decision();
        let terminal=match selected.decision{
            Decision::Revertir=>0,
            Decision::Revertido=>1,
            _=>return Err(Error::Authentication),
        };
        let mut matched=None;
        for delta in [1+terminal,2+terminal]{
            let Some(sequence)=selected.seq.checked_sub(delta) else{continue;};
            if sequence==0{continue;}
            let mut arm=selected.clone();arm.seq=sequence;arm.decision=Decision::Armado;
            let arm=BoundBootRecord::new(arm,self.bound.release_metadata_digest(),
                self.bound.transaction_metadata_digest()).map_err(|_|Error::Authentication)?;
            if sha256(&arm.format().map_err(|_|Error::Authentication)?)==approved{
                if matched.replace(arm).is_some(){return Err(Error::Authentication);}
            }
        }
        matched.ok_or(Error::Authentication)
    }
    pub(in crate::encrypted_storage::pooled::relocation) fn selected_decision(&self)->&BoundBootRecord{&self.bound}
    pub(in crate::encrypted_storage::pooled::relocation) fn selected_pair(&self)->&kernel_pair::Record{&self.pair}
    pub(in crate::encrypted_storage::pooled::relocation) fn reversal_journal(&self)->&A2Journal{
        &self.journal
    }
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
                RestoreOutcome::NotPublished(_)=>{
                    if binding.state!=TxnState::Revirtiendo{return Err(Error::Authentication);}
                    Ok(Recovery::RootNotPublished)
                },
                RestoreOutcome::Published(r)=>{
                    if binding.phase!=Phase::Restored{
                        if binding.state!=TxnState::Revirtiendo{return Err(Error::Authentication);}
                        return Ok(Recovery::RestoreKernel{root:r.successor});
                    }
                    // Even a durable Restored phase does not prove that the
                    // installed bytes survived or belong to this ESP.
                    verify_image(&binding.kernel,read_installed)?;
                    if authority.current()?!=r.successor{return Err(Error::Authentication);}
                    if binding.state==TxnState::Revirtiendo{
                        return Ok(Recovery::FinishJournal{root:r.successor});
                    }
                    Ok(Recovery::OldPairVerified{root:r.successor})
                }
            }
        })();if result.is_err(){self.fenced=true;reloc.fenced=true;}result
    }
}


#[cfg(test)]
pub(super) mod tests{
    use super::*;
    use soso_update_core::txn::{bootrec::{BootRecord,NATIVE_BOOTREC_SIZE,NATIVE_SLOT_SIZE},
        journal::{Accion,Entrada,Progreso},metadata::{NativeMetadata,FileMetadata}};
    use alloc::collections::BTreeMap;

    pub(super) fn fixture()->(Vec<u8>,A2Journal,Vec<u8>,Vec<u8>){
        let id=TxnId::from_manifest(b"A2 manifest");
        let mut j=A2Journal::nuevo(id,"1.1.0","1.0.0");
        j.estado=TxnState::Revirtiendo;j.seq=8;
        j.kernel_anterior=Some(Contenido::de(b"old kernel"));
        j.kernel_nuevo=Some(Contenido::de(b"new kernel"));
        j.entradas.push(Entrada{accion:Accion::Reemplazar,progreso:Progreso::Aplicado,
            path:"etc/soso-release".into(),nuevo:Some(Contenido::de(b"1.1.0")),
            respaldo:Some(Contenido::de(b"1.0.0"))});
        let mut files=BTreeMap::new();
        files.insert("etc/soso-release".into(),FileMetadata{uid:0,gid:0,mode:0o644,mtime:0});
        let inventory=NativeMetadata::new(&j,files.clone(),files).unwrap().format(&j).unwrap();
        let mut first=BootRecord::nuevo(Decision::Armado,id,"1.1.0","1.0.0",1).con_punto(id);
        first.elevar_suelo("1.0.0").unwrap();
        let mut second=first.clone();second.seq=2;second.decision=Decision::Revertir;
        let mut boot=alloc::vec![0;NATIVE_BOOTREC_SIZE];
        for record in [first,second]{
            let offset=record.ranura()*NATIVE_SLOT_SIZE;
            let bytes=BoundBootRecord::new(record,sha256(b"publisher"),sha256(&inventory)).unwrap().format().unwrap();
            boot[offset..offset+NATIVE_SLOT_SIZE].copy_from_slice(&bytes);
        }
        let mut pair=kernel_pair::Record::new(id,"1.1.0","1.0.0",
            j.kernel_nuevo.clone().unwrap(),j.kernel_anterior.clone().unwrap()).unwrap();
        let mut raw=kernel_pair::Record::format_empty();
        for phase in [Phase::Staged,Phase::BackupReady,Phase::Applying,Phase::Installed,Phase::Booted,Phase::Reverting]{
            if phase!=Phase::Staged{pair=pair.advance(phase).unwrap();}
            let offset=soso_update_core::record::ranura(pair.seq,kernel_pair::SLOTS)*kernel_pair::SLOT_SIZE;
            raw[offset..offset+kernel_pair::SLOT_SIZE].copy_from_slice(&pair.format_slot().unwrap());
        }
        (boot,j,raw,inventory)
    }

    pub(super) fn bind(boot:&[u8],j:&A2Journal,pair:&[u8],inventory:&[u8],esp:[u8;32],kernel:&[u8])
        ->Result<Binding,Error>{
        let journal=j.format();
        let mut copies=[None,None];copies[(j.seq%2) as usize]=Some(journal.as_slice());
        Binding::from_durable(boot,copies,pair,b"A2 manifest",b"publisher",inventory,esp,sha256(b"publisher"),
            |offset,out|{
                let from=offset as usize;
                let bytes=kernel.get(from..from+out.len()).ok_or(Error::Authentication)?;
                out.copy_from_slice(bytes);Ok(())
            })
    }

    #[test]
    fn a2_binding_rejects_kernel_and_inventory_substitution_and_tracks_restored_phase(){
        let (boot,mut j,mut pair,inventory)=fixture();
        let before=bind(&boot,&j,&pair,&inventory,[7;32],b"old kernel").unwrap();
        let initial=BoundBootRecord::parse(&boot[NATIVE_SLOT_SIZE..2*NATIVE_SLOT_SIZE]).unwrap();
        let approved=sha256(&initial.format().unwrap());
        assert_eq!(before.prepared_arm(approved).unwrap(),initial);
        assert!(before.prepared_arm([0;32]).is_err());
        assert_eq!(before.reversal_journal(),&j);
        assert_eq!(before.phase,Phase::Reverting);
        assert!(bind(&boot,&j,&pair,&inventory,[7;32],b"bad kernel").is_err());
        assert!(bind(&boot,&j,&pair,b"wrong",[7;32],b"old kernel").is_err());
        let foreign=bind(&boot,&j,&pair,&inventory,[8;32],b"old kernel").unwrap();
        assert_ne!(before.commitment(),foreign.commitment());
        let next=kernel_pair::pick(&pair).unwrap().advance(Phase::Restored).unwrap();
        let offset=soso_update_core::record::ranura(next.seq,kernel_pair::SLOTS)*kernel_pair::SLOT_SIZE;
        pair[offset..offset+kernel_pair::SLOT_SIZE].copy_from_slice(&next.format_slot().unwrap());
        j.estado=TxnState::Revertido;j.seq+=1;j.entradas[0].progreso=Progreso::Restaurado;
        let after=bind(&boot,&j,&pair,&inventory,[7;32],b"old kernel").unwrap();
        assert_eq!(after.phase,Phase::Restored);
        assert_eq!(before.commitment(),after.commitment());
        assert!(after.terminal.is_none());
        let mut final_boot=boot.clone();
        let selected=BoundBootRecord::pick(&boot).unwrap();
        let mut decision=selected.decision().clone();
        decision.seq+=1;decision.decision=Decision::Revertido;
        let offset=decision.ranura()*NATIVE_SLOT_SIZE;
        let record=BoundBootRecord::new(decision,selected.release_metadata_digest(),
            selected.transaction_metadata_digest()).unwrap().format().unwrap();
        final_boot[offset..offset+NATIVE_SLOT_SIZE].copy_from_slice(&record);
        let terminal=bind(&final_boot,&j,&pair,&inventory,[7;32],b"old kernel").unwrap();
        assert_eq!(terminal.commitment(),before.commitment());
        assert!(terminal.terminal.is_some());
        assert_eq!(terminal.prepared_arm(approved).unwrap(),initial);
        assert!(terminal.prepared_arm([99;32]).is_err());
        let (_,unfinished,unrestored,_)=fixture();
        assert!(bind(&final_boot,&unfinished,&unrestored,&inventory,[7;32],b"old kernel").is_err());
    }
}
