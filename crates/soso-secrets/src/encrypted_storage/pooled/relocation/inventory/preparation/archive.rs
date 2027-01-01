//! Encrypted recovery evidence selected outside the restored catalog.
//! Root restoration and EFI writes are separate gated operations.
//! All caller-supplied observations must be authenticated and fresh
//! under the independent exclusive leases.
use super::*;
use super::super::super::retention::a2::Binding;
use soso_update_core::txn::bootrec::NATIVE_BOOTREC_SIZE;

const MAGIC:&[u8;8]=b"SOSOAR02";
const PARTS:usize=10;
const HEADER:usize=104+8*PARTS;
const LIMIT:usize=HEADER+6*MAX_RECORD+2*NATIVE_BOOTREC_SIZE+2*kernel_pair::IMAGE_SIZE+68;

pub struct ReversalEvidence<'a>{
    pub boot:&'a [u8],
    pub pair:&'a [u8],
    pub esp:[u8;32],
    pub esp_guid:&'a str,
    pub exclusion_policy:[u8;32],
}
struct Bundle<'a>{
    esp:[u8;32],policy:[u8;32],binding:[u8;32],
    // journal, manifest, publisher metadata, txn metadata, point,
    // reversal EFI/pair candidates, ESP GUID, and (for a requested
    // reversal) the exact observed predecessor EFI and pair images.
    // Candidate bytes are not evidence of firmware publication.
    parts:[&'a [u8];PARTS],
}
impl<'a> Bundle<'a>{
    fn check(&self)->Result<(),Error>{
        if [self.esp,self.policy,self.binding].contains(&[0;32]) ||
            self.parts[..5].iter().any(|b|b.is_empty() || b.len()>MAX_RECORD) ||
            self.parts[5].len()!=NATIVE_BOOTREC_SIZE || self.parts[6].len()!=kernel_pair::IMAGE_SIZE ||
            self.parts[7].is_empty() || self.parts[7].len()>MAX_RECORD ||
            core::str::from_utf8(self.parts[7]).is_err() ||
            !((self.parts[8].is_empty() && self.parts[9].is_empty()) ||
                (self.parts[8].len()==NATIVE_BOOTREC_SIZE && self.parts[9].len()==kernel_pair::IMAGE_SIZE)){
            return Err(Error::Authentication);
        }
        Ok(())
    }
    fn encode(&self)->Result<zeroize::Zeroizing<Vec<u8>>,Error>{
        self.check()?;
        let len=self.parts.iter().try_fold(HEADER,|n,b|n.checked_add(b.len()))
            .ok_or(Error::InvalidContext)?;
        let mut bytes=zeroize::Zeroizing::new(Vec::new());
        bytes.try_reserve_exact(len).map_err(|_|Error::InvalidContext)?;
        bytes.extend_from_slice(MAGIC);
        for x in [self.esp,self.policy,self.binding]{bytes.extend_from_slice(&x);}
        for b in self.parts{bytes.extend_from_slice(&(b.len() as u64).to_le_bytes());}
        for b in self.parts{bytes.extend_from_slice(b);}
        Ok(bytes)
    }
    fn decode(bytes:&'a [u8])->Result<Self,Error>{
        if bytes.len()<HEADER || bytes.len()>LIMIT-68 || &bytes[..8]!=MAGIC{return Err(Error::Authentication);}
        let mut at=HEADER;let mut parts=[&[][..];PARTS];
        for (i,p) in parts.iter_mut().enumerate(){
            let n=usize::try_from(u64::from_le_bytes(bytes[104+8*i..112+8*i].try_into().unwrap()))
                .map_err(|_|Error::Authentication)?;
            let end=at.checked_add(n).ok_or(Error::Authentication)?;
            *p=bytes.get(at..end).ok_or(Error::Authentication)?;at=end;
        }
        if at!=bytes.len(){return Err(Error::Authentication);}
        let value=Self{esp:bytes[8..40].try_into().unwrap(),policy:bytes[40..72].try_into().unwrap(),
            binding:bytes[72..104].try_into().unwrap(),parts};
        value.check()?;Ok(value)
    }
    fn initial(&self)->Result<A2Journal,Error>{
        let j=A2Journal::parse(self.parts[0]).map_err(|_|Error::Authentication)?;
        if j.estado!=TxnState::Revirtiendo || j.format()!=self.parts[0]{return Err(Error::Authentication);}
        j.validate_native().map_err(|_|Error::Authentication)?;Ok(j)
    }
    // Deterministic canonical projection; not evidence by itself.
    // The independently selected RestoredJournal authorizes exactly
    // this projection after the old root and kernel have been measured.
    fn completed(&self)->Result<A2Journal,Error>{
        let mut journal=self.initial()?;
        for e in &mut journal.entradas{
            if !matches!(e.progreso,Progreso::Respaldado|Progreso::Aplicado){return Err(Error::Authentication);}
            e.progreso=Progreso::Restaurado;
            journal.seq=journal.seq.checked_add(1).ok_or(Error::Authentication)?;
        }
        journal.avanzar(soso_update_core::txn::TxnEvent::ReversionCompleta)
            .map_err(|_|Error::Authentication)?;
        journal.validate_native().map_err(|_|Error::Authentication)?;
        Ok(journal)
    }
    fn check_binding(&self,p:Prepared,binding:&Binding,terminal:bool)->Result<(),Error>{
        if self.binding!=binding.commitment() || digest(self.parts[4])!=p.point{
            return Err(Error::Authentication);
        }
        let arm=binding.prepared_arm(p.decision)?;
        let guid=core::str::from_utf8(self.parts[7]).map_err(|_|Error::Authentication)?;
        if exclusion(&Evidence{bound:&arm,esp_guid:guid,exclusion:self.policy})?!=p.exclusion{
            return Err(Error::Authentication);
        }
        let initial=BoundBootRecord::pick(self.parts[5]).map_err(|_|Error::Authentication)?;
        if initial.decision().decision!=Decision::Revertir{return Err(Error::Authentication);}
        let mut expected=initial.decision().clone();
        let journal=if terminal{
            // The coordinator consumes the durable completed journal
            // while EFI still says Revertir, then may publish Revertido.
            if binding.selected_decision().decision().decision==Decision::Revertido{
                expected.seq=expected.seq.checked_add(1).ok_or(Error::Authentication)?;
                expected.decision=Decision::Revertido;
            }
            self.completed()?
        }else{self.initial()?};
        let selected=BoundBootRecord::new(expected,initial.release_metadata_digest(),
            initial.transaction_metadata_digest()).map_err(|_|Error::Authentication)?;
        if binding.selected_decision()!=&selected || binding.reversal_journal()!=&journal{
            return Err(Error::Authentication);
        }
        let initial_pair=kernel_pair::pick(self.parts[6]).map_err(|_|Error::Authentication)?;
        let observed=binding.selected_pair();
        if initial_pair.phase==Phase::Reverting{
            let restored=initial_pair.advance(Phase::Restored).map_err(|_|Error::Authentication)?;
            if observed!=&initial_pair && observed!=&restored{return Err(Error::Authentication);}
        }else if initial_pair.phase!=Phase::Restored || observed!=&initial_pair{
            return Err(Error::Authentication);
        }
        if terminal && observed.phase!=Phase::Restored{return Err(Error::Authentication);}
        Ok(())
    }
}
fn context(c:&Context,e:&Entry,predecessor:RootPin)->Result<[u8;32],Error>{
    let p=e.prepared.ok_or(Error::Authentication)?;
    c.config.check_root(predecessor)?;
    use sha2::{Digest,Sha256};
    let mut h=Sha256::new();
    h.update(b"soso detached rollback archive context v1\0");h.update(c.profile);h.update(c.owner);
    h.update(e.transaction.anchor.commitment()?);h.update(e.transaction.release);
    h.update(p.decision);h.update(p.exclusion);h.update(predecessor.generation.to_le_bytes());
    h.update(predecessor.digest);Ok(h.finalize().into())
}
fn load(c:&Context,pool:&mut impl RegistryPool,key:&DataKey,e:&Entry,a:Archive)
    ->Result<zeroize::Zeroizing<Vec<u8>>,Error>{
    let len=usize::try_from(a.len).map_err(|_|Error::Authentication)?;
    if len<68 || len>LIMIT || a.allocation.pool!=c.config.pool ||
        a.allocation.owner!=c.archive_owner(e.transaction) ||
        a.allocation.blocks!=a.len.div_ceil(BLOCK_SIZE as u64){return Err(Error::Authentication);}
    let bytes=pool.read_registry(a.allocation,len).map_err(|_|Error::Authentication)?;
    if bytes.len()!=len{return Err(Error::Authentication);}
    crate::block::open_ota_archive(key,context(c,e,a.predecessor)?,a.digest,&bytes)
}
pub(in crate::encrypted_storage::pooled::relocation::inventory) fn check_binding(
    c:&Context,pool:&mut impl RegistryPool,key:&DataKey,e:&Entry,binding:&Binding,terminal:bool)
    ->Result<(),Error>{
    let a=e.archive.ok_or(Error::Authentication)?;
    let plain=load(c,pool,key,e,a)?;
    Bundle::decode(&plain)?.check_binding(e.prepared.ok_or(Error::Authentication)?,binding,terminal)
}

// What the terminal EFI writer needs from either authority layout: a
// fresh verified old pair before the write, and the complete terminal
// evidence after it. Private: no caller supplies its own verifier.
pub(super) trait TerminalEvidence{
    fn pair_verified<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,N:NvDigest,S:Slots>(
        &mut self,inventory:&mut Inventory<'_,N,S>,reloc:&mut Relocation<'_,M,T>,pool:&mut P,
        root:&mut A,key:&DataKey,binding:&Binding,approval:[u8;32],
        read_installed:impl FnMut(u64,&mut [u8])->Result<(),Error>)->Result<RootPin,Error>;
    fn reverted<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,N:NvDigest,S:Slots>(
        &mut self,inventory:&mut Inventory<'_,N,S>,reloc:&mut Relocation<'_,M,T>,pool:&mut P,
        root:&mut A,key:&DataKey,predecessor:RootPin,binding:&Binding,approval:[u8;32],
        exclusion:[u8;32],read_installed:impl FnMut(u64,&mut [u8])->Result<(),Error>)->Result<(),Error>;
}
struct PhysicalReversal<'a,'r,'q,'c,R,U,Q,V,K,W>{
    retention:&'a mut Retention<'r,R,U>,
    receipt:&'a mut nv_checkpoint::Journal<'q,Q,V>,
    coordinator:&'a mut nv_checkpoint::Journal<'c,K,W>,
}
impl<R:NvDigest,U:Slots,Q:NvDigest,V:Slots,K:NvDigest,W:Slots> TerminalEvidence
    for PhysicalReversal<'_,'_,'_,'_,R,U,Q,V,K,W>{
    fn pair_verified<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,N:NvDigest,S:Slots>(
        &mut self,inventory:&mut Inventory<'_,N,S>,reloc:&mut Relocation<'_,M,T>,pool:&mut P,
        root:&mut A,key:&DataKey,binding:&Binding,approval:[u8;32],
        read_installed:impl FnMut(u64,&mut [u8])->Result<(),Error>)->Result<RootPin,Error>{
        use super::super::super::retention::a2::{coordinator::Stage,Recovery};
        match inventory.recover_archived_reversal(reloc,pool,root,key,self.retention,self.receipt,
            self.coordinator,binding,approval,read_installed)?{
            (Stage::PairVerified,Recovery::OldPairVerified{root})=>Ok(root),
            _=>Err(Error::Authentication),
        }
    }
    fn reverted<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,N:NvDigest,S:Slots>(
        &mut self,inventory:&mut Inventory<'_,N,S>,reloc:&mut Relocation<'_,M,T>,pool:&mut P,
        root:&mut A,key:&DataKey,predecessor:RootPin,binding:&Binding,approval:[u8;32],
        exclusion:[u8;32],read_installed:impl FnMut(u64,&mut [u8])->Result<(),Error>)->Result<(),Error>{
        inventory.verified_reversal(reloc,pool,root,key,self.retention,self.receipt,self.coordinator,
            predecessor,binding,approval,exclusion,read_installed).map(|_|())
    }
}

/// Digest of the canonical terminal journal held by the selected archive.
pub(super) fn completed_digest(c:&Context,pool:&mut impl RegistryPool,key:&DataKey,e:&Entry)
    ->Result<[u8;32],Error>{
    let plain=load(c,pool,key,e,e.archive.ok_or(Error::Authentication)?)?;
    Ok(digest(&Bundle::decode(&plain)?.completed()?.format()))
}

impl<N:NvDigest,S:Slots> Inventory<'_,N,S>{
    fn observe_archive<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey,
        retention:&mut impl RetentionEvidence,evidence:&ReversalEvidence<'_>,
        read_retained:impl FnMut(u64,&mut [u8])->Result<(),Error>)
        ->Result<(Entry,RootPin,zeroize::Zeroizing<Vec<u8>>),Error>{
        let history=self.current(pool)?;
        let e=*history.pending().ok_or(Error::Authentication)?;
        let p=e.prepared.ok_or(Error::Authentication)?;
        if e.health.is_some() || e.restored_journal.is_some(){return Err(Error::Authentication);}
        let selected=BoundBootRecord::pick(evidence.boot).map_err(|_|Error::Authentication)?;
        if selected.decision().decision!=Decision::Revertir ||
            selected.decision().id.0!=e.transaction.anchor.transaction ||
            selected.release_metadata_digest()!=e.transaction.release{return Err(Error::Authentication);}
        let predecessor=root.current()?;
        let slots=validate_floor(self.context.config.request,self.context.config.floor)?.slots();
        let (mut journal,manifest,release,metadata,point)={
            let (mut device,mut authority)=reloc.attach_pooled(pool,root)?;
            let mut storage=Storage::attach_current(&mut device,&mut authority)?;
            let identity=sosofs::permissions::Identity{uid:0,gid:0,groups:&[]};
            let mut view=ReadView::open(&mut storage,&mut authority,key,identity,1,slots)
                .map_err(|_|Error::Authentication)?;
            let base=alloc::format!("{BASE}/{}",selected.decision().dir);
            let mut read=|name:&str|view.ota_record(&alloc::format!("{base}/{name}"),MAX_RECORD)
                .map_err(|_|Error::Authentication);
            let a=read("diario.0")?;let b=read("diario.1")?;
            let j=A2Journal::pick_native([a.as_deref(),b.as_deref()]).map_err(|_|Error::Authentication)?;
            (j,read(NATIVE_MANIFEST_NAME)?.ok_or(Error::Authentication)?,
                read(NATIVE_RELEASE_METADATA_NAME)?.ok_or(Error::Authentication)?,
                read(NATIVE_TRANSACTION_METADATA_NAME)?.ok_or(Error::Authentication)?,
                read("punto.rec")?.ok_or(Error::Authentication)?)
        };
        if !matches!(journal.estado,TxnState::Aplicando|TxnState::Probando){return Err(Error::Authentication);}
        let prior=journal.clone();
        if let Some(trial)=e.trial{
            // A consumed trial may be reverted only from the precise
            // tested root and the consecutive firmware successor.
            // Session loss is not authority to substitute another pair.
            if predecessor!=trial.root || prior.estado!=TxnState::Probando ||
                digest(&prior.format())!=trial.journal || evidence.esp!=trial.esp{
                return Err(Error::Authentication);
            }
            let mut decision=selected.decision().clone();
            decision.seq=decision.seq.checked_sub(1).ok_or(Error::Authentication)?;
            decision.decision=Decision::Probando;
            let decision=BoundBootRecord::new(decision,selected.release_metadata_digest(),
                selected.transaction_metadata_digest()).map_err(|_|Error::Authentication)?;
            if digest(&decision.format().map_err(|_|Error::Authentication)?)!=trial.decision{
                return Err(Error::Authentication);
            }
            let actual=kernel_pair::pick(evidence.pair).map_err(|_|Error::Authentication)?;
            let mut old=actual.clone();
            let reverting=match actual.phase{
                Phase::Reverting=>actual.clone(),
                Phase::Restored=>{
                    old.phase=Phase::Reverting;
                    old.seq=old.seq.checked_sub(1).ok_or(Error::Authentication)?;
                    if old.advance(Phase::Restored).map_err(|_|Error::Authentication)?!=actual{
                        return Err(Error::Authentication);
                    }
                    old.clone()
                },
                _=>return Err(Error::Authentication),
            };
            old=reverting.clone();old.phase=Phase::Booted;
            old.seq=old.seq.checked_sub(1).ok_or(Error::Authentication)?;
            if old.advance(Phase::Reverting).map_err(|_|Error::Authentication)?!=reverting ||
                digest(&old.format_slot().map_err(|_|Error::Authentication)?)!=trial.pair{
                return Err(Error::Authentication);
            }
        }
        journal.avanzar(soso_update_core::txn::TxnEvent::ReversionSolicitada)
            .map_err(|_|Error::Authentication)?;
        let raw=zeroize::Zeroizing::new(journal.format());
        let mut copies=[None,None];copies[(journal.seq%2) as usize]=Some(raw.as_slice());
        let binding=Binding::from_durable(evidence.boot,copies,evidence.pair,&manifest,&release,&metadata,
            evidence.esp,e.transaction.release,read_retained)?;
        let arm=binding.prepared_arm(p.decision)?;
        let preparation=Evidence{bound:&arm,esp_guid:evidence.esp_guid,exclusion:evidence.exclusion_policy};
        let (_,observed)=self.observe_application(reloc,pool,root,key,retention,&preparation,true)?;
        if observed!=prior || root.current()?!=predecessor || self.current(pool)?!=history{
            return Err(Error::Authentication);
        }
        let bundle=Bundle{esp:evidence.esp,policy:evidence.exclusion_policy,binding:binding.commitment(),
            parts:[&raw,&manifest,&release,&metadata,&point,evidence.boot,evidence.pair,evidence.esp_guid.as_bytes(),&[],&[]]};
        bundle.check_binding(p,&binding,false)?;
        Ok((e,predecessor,bundle.encode()?))
    }

    /// Construct a prospective Revertir envelope while the actual
    /// firmware still selects Armado/Probando. The archived Reverting
    /// pair is likewise a candidate, not an observation of UEFI.
    /// No Binding derived from these candidate bytes escapes admission.
    fn observe_request<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey,
        retention:&mut impl RequestEvidence,
        evidence:&ReversalEvidence<'_>,running:&Contenido,
        mut read_installed:impl FnMut(u64,&mut [u8])->Result<(),Error>,
        read_retained:impl FnMut(u64,&mut [u8])->Result<(),Error>)
        ->Result<(Entry,RootPin,zeroize::Zeroizing<Vec<u8>>),Error>{
        use soso_update_core::txn::bootrec::{BoundBootPublication,NATIVE_SLOT_SIZE};
        let history=self.current(pool)?;
        let e=history.pending().ok_or(Error::Authentication)?;
        if e.health.is_some() || e.restored_journal.is_some(){return Err(Error::Authentication);}
        retention.request_unused(pool,e)?;
        let selected=BoundBootRecord::pick(evidence.boot).map_err(|_|Error::Authentication)?;
        if !matches!(selected.decision().decision,Decision::Armado|Decision::Probando){
            return Err(Error::Authentication);
        }
        let pair=kernel_pair::pick(evidence.pair).map_err(|_|Error::Authentication)?;
        pair.validate_for(&selected).map_err(|_|Error::Authentication)?;
        if pair.phase!=Phase::Booted || running!=&pair.new_kernel{return Err(Error::Authentication);}
        if let Some(t)=e.trial{
            if selected.decision().decision!=Decision::Probando || root.current()?!=t.root ||
                evidence.esp!=t.esp ||
                digest(&selected.format().map_err(|_|Error::Authentication)?)!=t.decision ||
                digest(&pair.format_slot().map_err(|_|Error::Authentication)?)!=t.pair{
                return Err(Error::Authentication);
            }
        }
        super::super::confirmation::measure(&pair.new_kernel,&mut read_installed)?;
        let mut next=selected.decision().clone();
        next.seq=next.seq.checked_add(1).ok_or(Error::Authentication)?;
        next.decision=Decision::Revertir;
        let next=BoundBootRecord::new(next,selected.release_metadata_digest(),selected.transaction_metadata_digest())
            .map_err(|_|Error::Authentication)?;
        let offset=next.decision().ranura()*NATIVE_SLOT_SIZE;
        let publication=BoundBootPublication::prepare(evidence.boot,offset,&next.format().map_err(|_|Error::Authentication)?)
            .map_err(|_|Error::Authentication)?;
        let mut boot=evidence.boot.to_vec();
        boot[offset..offset+NATIVE_SLOT_SIZE].copy_from_slice(publication.slot());
        publication.verify(&boot).map_err(|_|Error::Authentication)?;
        let phase=pair.advance(Phase::Reverting).map_err(|_|Error::Authentication)?;
        let publication=kernel_pair::Publication::prepare(evidence.pair,phase).map_err(|_|Error::Authentication)?;
        let mut pair_image=evidence.pair.to_vec();
        let at=publication.offset();
        pair_image[at..at+publication.slot().len()].copy_from_slice(publication.slot());
        publication.verify(&pair_image).map_err(|_|Error::Authentication)?;
        let prospective=ReversalEvidence{boot:&boot,pair:&pair_image,esp:evidence.esp,
            esp_guid:evidence.esp_guid,exclusion_policy:evidence.exclusion_policy};
        let (entry,predecessor,plain)=self.observe_archive(reloc,pool,root,key,retention,&prospective,read_retained)?;
        let mut b=Bundle::decode(&plain)?;
        // A selected trial must have completed the forward journal.
        // For Armado, a cut between the first file CAS and its progress
        // is admitted by observe_archive's exact inventory projection.
        let prior=b.initial()?;
        if selected.decision().decision==Decision::Probando{
            let p=entry.prepared.ok_or(Error::Authentication)?;
            let count=u64::try_from(prior.entradas.len()).map_err(|_|Error::InvalidContext)?;
            if prior.entradas.iter().any(|e|e.progreso!=Progreso::Aplicado) ||
                p.sequence.checked_add(count).and_then(|n|n.checked_add(4))!=Some(prior.seq){
                return Err(Error::Authentication);
            }
        }
        b.parts[8]=evidence.boot;b.parts[9]=evidence.pair;
        super::super::confirmation::measure(&pair.new_kernel,&mut read_installed)?;
        retention.request_unused(pool,e)?;
        if self.current(pool)?!=history || root.current()?!=predecessor{return Err(Error::Authentication);}
        Ok((entry,predecessor,b.encode()?))
    }

    /// Stage an independently verifiable reversal request BEFORE any
    /// EFI decision changes. Selection remains a separate approved CAS.
    pub fn stage_reversal_request<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,
        R:NvDigest,U:Slots,Q:NvDigest,V:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey,
        retention:&mut Retention<'_,R,U>,journals:&mut [&mut nv_checkpoint::Journal<'_,Q,V>;4],
        initials:[[u8;32];4],evidence:&ReversalEvidence<'_>,running:&Contenido,
        read_installed:impl FnMut(u64,&mut [u8])->Result<(),Error>,
        read_retained:impl FnMut(u64,&mut [u8])->Result<(),Error>)->Result<Archive,Error>{
        let mut gate=PhysicalForward{retention,journals,initials};
        self.stage_reversal_request_with_evidence(reloc,pool,root,key,&mut gate,evidence,running,read_installed,read_retained)
    }

    /// Same checked request, with the logical receipt and the four
    /// unused logical records of the single auxiliary selector.
    pub fn stage_reversal_request_multiplexed<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,
        R:NvDigest,U:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey,
        auxiliary:&mut auxiliary::Auxiliary<'_,R,U>,evidence:&ReversalEvidence<'_>,running:&Contenido,
        read_installed:impl FnMut(u64,&mut [u8])->Result<(),Error>,
        read_retained:impl FnMut(u64,&mut [u8])->Result<(),Error>)->Result<Archive,Error>{
        self.stage_reversal_request_with_evidence(reloc,pool,root,key,&mut MultiplexedRequest(auxiliary),evidence,running,read_installed,read_retained)
    }

    fn stage_reversal_request_with_evidence<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey,
        retention:&mut impl RequestEvidence,evidence:&ReversalEvidence<'_>,running:&Contenido,
        read_installed:impl FnMut(u64,&mut [u8])->Result<(),Error>,
        read_retained:impl FnMut(u64,&mut [u8])->Result<(),Error>)->Result<Archive,Error>{
        let result=(||{
            let (e,predecessor,plain)=self.observe_request(reloc,pool,root,key,retention,
                evidence,running,read_installed,read_retained)?;
            if let Some(a)=e.archive{
                if a.predecessor!=predecessor || load(&self.context,pool,key,&e,a)?.as_slice()!=plain.as_slice(){
                    return Err(Error::Authentication);
                }
                return Ok(a);
            }
            let bytes=crate::block::seal_ota_archive(key,context(&self.context,&e,predecessor)?,&plain)?;
            let allocation=pool.stage_registry(self.context.archive_owner(e.transaction),&bytes)
                .map_err(|_|Error::Authentication)?;
            let a=Archive{allocation,len:u64::try_from(bytes.len()).map_err(|_|Error::InvalidContext)?,
                digest:digest(&bytes),predecessor};
            if load(&self.context,pool,key,&e,a)?.as_slice()!=plain.as_slice() ||
                root.current()?!=predecessor{return Err(Error::Authentication);}
            Ok(a)
        })();if result.is_err(){self.fenced=true;reloc.fenced=true;}result
    }

    /// Select the exact encrypted request while EFI is still forward.
    /// From this CAS onward the forward applicator is fenced, even if
    /// power fails before the Revertir slot is published.
    pub fn select_reversal_request<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,
        R:NvDigest,U:Slots,Q:NvDigest,V:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey,
        retention:&mut Retention<'_,R,U>,journals:&mut [&mut nv_checkpoint::Journal<'_,Q,V>;4],
        initials:[[u8;32];4],evidence:&ReversalEvidence<'_>,running:&Contenido,
        read_installed:impl FnMut(u64,&mut [u8])->Result<(),Error>,
        read_retained:impl FnMut(u64,&mut [u8])->Result<(),Error>,
        a:Archive,plan:TransitionPlan,authorized:[u8;32])->Result<History,Error>{
        let mut gate=PhysicalForward{retention,journals,initials};
        self.select_reversal_request_with_evidence(reloc,pool,root,key,&mut gate,evidence,running,read_installed,read_retained,a,plan,authorized)
    }

    /// Same checked request, with the logical receipt and the four
    /// unused logical records of the single auxiliary selector.
    pub fn select_reversal_request_multiplexed<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,
        R:NvDigest,U:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey,
        auxiliary:&mut auxiliary::Auxiliary<'_,R,U>,evidence:&ReversalEvidence<'_>,running:&Contenido,
        read_installed:impl FnMut(u64,&mut [u8])->Result<(),Error>,
        read_retained:impl FnMut(u64,&mut [u8])->Result<(),Error>,
        a:Archive,plan:TransitionPlan,authorized:[u8;32])->Result<History,Error>{
        self.select_reversal_request_with_evidence(reloc,pool,root,key,&mut MultiplexedRequest(auxiliary),evidence,running,read_installed,read_retained,a,plan,authorized)
    }

    fn select_reversal_request_with_evidence<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey,
        retention:&mut impl RequestEvidence,evidence:&ReversalEvidence<'_>,running:&Contenido,
        read_installed:impl FnMut(u64,&mut [u8])->Result<(),Error>,
        read_retained:impl FnMut(u64,&mut [u8])->Result<(),Error>,
        a:Archive,plan:TransitionPlan,authorized:[u8;32])->Result<History,Error>{
        let result=(||{
            let (e,predecessor,plain)=self.observe_request(reloc,pool,root,key,retention,
                evidence,running,read_installed,read_retained)?;
            if a.predecessor!=predecessor || e.archive.is_some_and(|old|old!=a) ||
                load(&self.context,pool,key,&e,a)?.as_slice()!=plain.as_slice(){
                return Err(Error::Authentication);
            }
            self.publish_inner(reloc,pool,root,key,Transition::ArchiveReversal(a),plan,authorized)
        })();if result.is_err(){self.fenced=true;reloc.fenced=true;}result
    }

    /// Publish only the already selected request. The archive proves
    /// the authorized before/after images; actual EFI is read from the
    /// restricted writer, and an unchanged Booted pair is required.
    /// UEFI owns the subsequent physical Reverting/Restored phases.
    /// No kernel-pair mutation or restore is performed here.
    pub fn publish_archived_request<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,
        R:NvDigest,U:Slots,Q:NvDigest,V:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey,
        retention:&mut Retention<'_,R,U>,journals:&mut [&mut nv_checkpoint::Journal<'_,Q,V>;4],
        initials:[[u8;32];4],evidence:&ReversalEvidence<'_>,running:&Contenido,
        start_bytes:u64,failure_unit:u64,io:&mut impl soso_update_core::txn::native_publish::DecisionIo,
        read_installed:impl FnMut(u64,&mut [u8])->Result<(),Error>,
        read_retained:impl FnMut(u64,&mut [u8])->Result<(),Error>)->Result<BoundBootRecord,Error>{
        let mut gate=PhysicalForward{retention,journals,initials};
        self.publish_archived_request_with_evidence(reloc,pool,root,key,&mut gate,evidence,running,start_bytes,failure_unit,io,read_installed,read_retained)
    }

    /// Same checked request, with the logical receipt and the four
    /// unused logical records of the single auxiliary selector.
    pub fn publish_archived_request_multiplexed<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,
        R:NvDigest,U:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey,
        auxiliary:&mut auxiliary::Auxiliary<'_,R,U>,evidence:&ReversalEvidence<'_>,running:&Contenido,
        start_bytes:u64,failure_unit:u64,io:&mut impl soso_update_core::txn::native_publish::DecisionIo,
        read_installed:impl FnMut(u64,&mut [u8])->Result<(),Error>,
        read_retained:impl FnMut(u64,&mut [u8])->Result<(),Error>)->Result<BoundBootRecord,Error>{
        self.publish_archived_request_with_evidence(reloc,pool,root,key,&mut MultiplexedRequest(auxiliary),evidence,running,start_bytes,failure_unit,io,read_installed,read_retained)
    }

    fn publish_archived_request_with_evidence<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey,
        retention:&mut impl RequestEvidence,evidence:&ReversalEvidence<'_>,running:&Contenido,
        start_bytes:u64,failure_unit:u64,io:&mut impl soso_update_core::txn::native_publish::DecisionIo,
        read_installed:impl FnMut(u64,&mut [u8])->Result<(),Error>,
        read_retained:impl FnMut(u64,&mut [u8])->Result<(),Error>)->Result<BoundBootRecord,Error>{
        use soso_update_core::txn::bootrec::{BootLayout,BoundBootPublication,NATIVE_SLOT_SIZE};
        let result=(||{
            if start_bytes%4096!=0 || !BootLayout::Native.independent_slots(start_bytes,failure_unit){
                return Err(Error::Authentication);
            }
            let history=self.current(pool)?;
            let e=*history.pending().ok_or(Error::Authentication)?;
            let a=e.archive.ok_or(Error::Authentication)?;
            let plain=load(&self.context,pool,key,&e,a)?;
            let b=Bundle::decode(&plain)?;
            if b.parts[8].is_empty() || b.parts[9]!=evidence.pair ||
                b.esp!=evidence.esp || b.policy!=evidence.exclusion_policy ||
                b.parts[7]!=evidence.esp_guid.as_bytes() || root.current()?!=a.predecessor{
                return Err(Error::Authentication);
            }
            let before=io.read_image().map_err(|_|Error::Authentication)?;
            if before!=evidence.boot{return Err(Error::Authentication);}
            // Revalidate the archived prospective request from its
            // original predecessor, without mistaking it for current EFI.
            let original=ReversalEvidence{boot:b.parts[8],pair:b.parts[9],esp:evidence.esp,
                esp_guid:evidence.esp_guid,exclusion_policy:evidence.exclusion_policy};
            let (_,predecessor,observed)=self.observe_request(reloc,pool,root,key,retention,
                &original,running,read_installed,read_retained)?;
            if predecessor!=a.predecessor || observed.as_slice()!=plain.as_slice(){
                return Err(Error::Authentication);
            }
            let next=BoundBootRecord::pick(b.parts[5]).map_err(|_|Error::Authentication)?;
            let offset=next.decision().ranura()*NATIVE_SLOT_SIZE;
            let old=BoundBootRecord::pick(b.parts[8]).map_err(|_|Error::Authentication)?;
            let selected=BoundBootRecord::pick(&before).map_err(|_|Error::Authentication)?;
            if before.as_slice()!=b.parts[5]{
                if selected!=old || before.len()!=NATIVE_BOOTREC_SIZE{return Err(Error::Authentication);}
                // A torn ordered slot write may leave old, candidate
                // or blank bytes in that slot only. Never repair any
                // other slot or accept a foreign valid decision.
                for (i,&byte) in before.iter().enumerate(){
                    if (offset..offset+NATIVE_SLOT_SIZE).contains(&i){
                        if byte!=b.parts[8][i] && byte!=b.parts[5][i] &&
                            !matches!(byte,0|b'\n'|0xff){return Err(Error::Authentication);}
                    }else if byte!=b.parts[8][i]{return Err(Error::Authentication);}
                }
                let publication=BoundBootPublication::prepare(&before,offset,
                    &next.format().map_err(|_|Error::Authentication)?).map_err(|_|Error::Authentication)?;
                publication.verify(b.parts[5]).map_err(|_|Error::Authentication)?;
                if io.read_image().map_err(|_|Error::Authentication)?!=before ||
                    root.current()?!=predecessor || self.current(pool)?!=history{return Err(Error::Authentication);}
                let slot=publication.slot().try_into().map_err(|_|Error::Authentication)?;
                io.write_slot(offset/NATIVE_SLOT_SIZE,slot).map_err(|_|Error::Authentication)?;
                io.flush().map_err(|_|Error::Authentication)?;
            }else if selected!=next{return Err(Error::Authentication);}
            let after=io.read_image().map_err(|_|Error::Authentication)?;
            if after.as_slice()!=b.parts[5] || root.current()?!=predecessor ||
                self.current(pool)?!=history{return Err(Error::Authentication);}
            retention.request_unused(pool,&e)?;
            Ok(next)
        })();if result.is_err(){self.fenced=true;reloc.fenced=true;io.fence_uncertain();}result
    }

    /// Stage only a verified candidate. Unselected allocations are
    /// not authority; do not reclaim or reuse their owner implicitly.
    pub fn stage_reversal_archive<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,R:NvDigest,U:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey,
        retention:&mut Retention<'_,R,U>,evidence:&ReversalEvidence<'_>,
        read_retained:impl FnMut(u64,&mut [u8])->Result<(),Error>)->Result<Archive,Error>{
        let result=(||{
            let (e,predecessor,plain)=self.observe_archive(reloc,pool,root,key,retention,evidence,read_retained)?;
            if let Some(a)=e.archive{
                if a.predecessor!=predecessor || load(&self.context,pool,key,&e,a)?.as_slice()!=plain.as_slice(){
                    return Err(Error::Authentication);
                }
                return Ok(a);
            }
            let bytes=crate::block::seal_ota_archive(key,context(&self.context,&e,predecessor)?,&plain)?;
            let allocation=pool.stage_registry(self.context.archive_owner(e.transaction),&bytes)
                .map_err(|_|Error::Authentication)?;
            let a=Archive{allocation,len:u64::try_from(bytes.len()).map_err(|_|Error::InvalidContext)?,
                digest:digest(&bytes),predecessor};
            if load(&self.context,pool,key,&e,a)?.as_slice()!=plain.as_slice() ||
                root.current()?!=predecessor{return Err(Error::Authentication);}
            Ok(a)
        })();if result.is_err(){self.fenced=true;reloc.fenced=true;}result
    }

    /// Verify the exact candidate again before selecting its locator.
    /// After a lost response the same locator is checked, never resealed.
    pub fn publish_reversal_archive<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,R:NvDigest,U:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey,
        retention:&mut Retention<'_,R,U>,evidence:&ReversalEvidence<'_>,
        read_retained:impl FnMut(u64,&mut [u8])->Result<(),Error>,
        a:Archive,plan:TransitionPlan,authorized:[u8;32])->Result<History,Error>{
        let result=(||{
            let (e,predecessor,plain)=self.observe_archive(reloc,pool,root,key,retention,evidence,read_retained)?;
            if a.predecessor!=predecessor || e.archive.is_some_and(|old|old!=a) ||
                load(&self.context,pool,key,&e,a)?.as_slice()!=plain.as_slice(){return Err(Error::Authentication);}
            self.publish_inner(reloc,pool,root,key,Transition::ArchiveReversal(a),plan,authorized)
        })();if result.is_err(){self.fenced=true;reloc.fenced=true;}result
    }

    /// Resume the root-only restore under the exact selected archive.
    /// No new rollback candidate can replace an already selected receipt.
    pub fn restore_archived<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,
        R:NvDigest,U:Slots,Q:NvDigest,V:Slots,C:NvDigest,W:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey,
        retention:&mut Retention<'_,R,U>,receipt:&mut nv_checkpoint::Journal<'_,Q,V>,
        receipt_initial:[u8;32],coordinator:&mut nv_checkpoint::Journal<'_,C,W>,
        binding:&Binding,restore_approval:[u8;32])->Result<super::super::super::retention::RestoreReceipt,Error>{
        let result=(||{
            let history=self.current(pool)?;
            let e=history.pending().ok_or(Error::Authentication)?;
            let a=e.archive.ok_or(Error::Authentication)?;
            self.check_retention(reloc,retention,e,binding.transaction_id())?;
            if e.restored_journal.is_some() || receipt.binding()!=e.transaction.authorities[1] ||
                coordinator.binding()!=e.transaction.authorities[2]{return Err(Error::Authentication);}
            check_binding(&self.context,pool,key,e,binding,false)?;
            let retained=e.retained.ok_or(Error::Authentication)?;
            self.verify_retention(reloc,pool,root,key,retention,e,retained)?;
            let restored=retention.restore_a2_coordinated(reloc,pool,root,key,receipt,receipt_initial,
                coordinator,a.predecessor,binding,restore_approval)?;
            if self.current(pool)?!=history{return Err(Error::Authentication);}
            Ok(restored)
        })();if result.is_err(){self.fenced=true;reloc.fenced=true;}result
    }

    /// Recover coordinator progress using only the selected detached
    /// evidence. Before RecordRestored, the journal remains Revirtiendo;
    /// after its NV selection, the canonical Revertido journal may
    /// advance PairVerified. Neither observation grants a boot permit.
    pub fn recover_archived_reversal<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,
        R:NvDigest,U:Slots,Q:NvDigest,V:Slots,C:NvDigest,W:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey,
        retention:&mut Retention<'_,R,U>,receipt:&mut nv_checkpoint::Journal<'_,Q,V>,
        coordinator:&mut nv_checkpoint::Journal<'_,C,W>,binding:&Binding,restore_approval:[u8;32],
        read_installed:impl FnMut(u64,&mut [u8])->Result<(),Error>)
        ->Result<(super::super::super::retention::a2::coordinator::Stage,
            super::super::super::retention::a2::Recovery),Error>{
        let result=(||{
            let history=self.current(pool)?;
            let e=history.pending().ok_or(Error::Authentication)?;
            let a=e.archive.ok_or(Error::Authentication)?;
            self.check_retention(reloc,retention,e,binding.transaction_id())?;
            if receipt.binding()!=e.transaction.authorities[1] ||
                coordinator.binding()!=e.transaction.authorities[2]{return Err(Error::Authentication);}
            check_binding(&self.context,pool,key,e,binding,e.restored_journal.is_some())?;
            if let Some(selected)=e.restored_journal{
                if selected.root!=root.current()? || selected.digest!=digest(&binding.reversal_journal().format()){
                    return Err(Error::Authentication);
                }
            }
            self.verify_retention(reloc,pool,root,key,retention,e,e.retained.ok_or(Error::Authentication)?)?;
            let observed=retention.recover_a2_coordinated(reloc,pool,root,key,receipt,coordinator,
                a.predecessor,binding,restore_approval,read_installed)?;
            use super::super::super::retention::a2::{coordinator::Stage,Recovery};
            match e.restored_journal{
                Some(j) if observed==(Stage::PairVerified,Recovery::OldPairVerified{root:j.root})=>{},
                None if observed.0<Stage::PairVerified=>{},
                _=>return Err(Error::Authentication),
            }
            if self.current(pool)?!=history{return Err(Error::Authentication);}
            Ok(observed)
        })();if result.is_err(){self.fenced=true;reloc.fenced=true;}result
    }

    /// The caller first advances the independent rollback coordinator
    /// to KernelMeasured using a fresh Revirtiendo binding, then obtains
    /// independent approval for this exact inventory transition.
    pub fn verified_restored_journal<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,
        R:NvDigest,U:Slots,Q:NvDigest,V:Slots,C:NvDigest,W:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey,
        retention:&mut Retention<'_,R,U>,receipt:&mut nv_checkpoint::Journal<'_,Q,V>,
        coordinator:&mut nv_checkpoint::Journal<'_,C,W>,binding:&Binding,restore_approval:[u8;32],
        read_installed:impl FnMut(u64,&mut [u8])->Result<(),Error>)->Result<RestoredJournal,Error>{
        let result=(||{
            let history=self.current(pool)?;
            let e=history.pending().ok_or(Error::Authentication)?;
            let a=e.archive.ok_or(Error::Authentication)?;
            self.check_retention(reloc,retention,e,binding.transaction_id())?;
            if receipt.binding()!=e.transaction.authorities[1] ||
                coordinator.binding()!=e.transaction.authorities[2]{return Err(Error::Authentication);}
            let plain=load(&self.context,pool,key,e,a)?;
            let b=Bundle::decode(&plain)?;
            let completed=binding.reversal_journal().estado==TxnState::Revertido;
            if completed && e.restored_journal.is_none(){return Err(Error::Authentication);}
            b.check_binding(e.prepared.ok_or(Error::Authentication)?,binding,completed)?;
            self.verify_retention(reloc,pool,root,key,retention,e,e.retained.ok_or(Error::Authentication)?)?;
            let live=retention.verify_inventory_restored_journal(reloc,pool,root,key,receipt,coordinator,
                a.predecessor,binding,restore_approval,completed,read_installed)?;
            let candidate=RestoredJournal{root:live,digest:digest(&b.completed()?.format())};
            if e.restored_journal.is_some_and(|old|old!=candidate) ||
                self.current(pool)?!=history || root.current()?!=live{return Err(Error::Authentication);}
            Ok(candidate)
        })();if result.is_err(){self.fenced=true;reloc.fenced=true;}result
    }

    /// Select the canonical terminal journal outside the restored root.
    /// Repeat the independent measurement and exact proof at the CAS.
    pub fn publish_restored_journal<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,
        R:NvDigest,U:Slots,Q:NvDigest,V:Slots,C:NvDigest,W:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey,
        retention:&mut Retention<'_,R,U>,receipt:&mut nv_checkpoint::Journal<'_,Q,V>,
        coordinator:&mut nv_checkpoint::Journal<'_,C,W>,binding:&Binding,restore_approval:[u8;32],
        read_installed:impl FnMut(u64,&mut [u8])->Result<(),Error>,
        plan:TransitionPlan,authorized:[u8;32])->Result<History,Error>{
        let j=self.verified_restored_journal(reloc,pool,root,key,retention,receipt,coordinator,
            binding,restore_approval,read_installed)?;
        self.publish_inner(reloc,pool,root,key,Transition::RecordRestored(j),plan,authorized)
    }

    /// Publish the final EFI Revertido decision from selected detached
    /// evidence, only after authenticating the restored root, measured
    /// old kernel and independent coordinator. No terminal inventory
    /// close, boot permit or reclamation is performed here.
    /// Caller holds certified exclusive ESP, pair, root and NV leases.
    pub fn publish_archived_reverted<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,
        R:NvDigest,U:Slots,Q:NvDigest,V:Slots,C:NvDigest,W:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey,
        retention:&mut Retention<'_,R,U>,receipt:&mut nv_checkpoint::Journal<'_,Q,V>,
        coordinator:&mut nv_checkpoint::Journal<'_,C,W>,evidence:&ReversalEvidence<'_>,
        restore_approval:[u8;32],start_bytes:u64,failure_unit:u64,
        io:&mut impl soso_update_core::txn::native_publish::DecisionIo,
        read_installed:impl FnMut(u64,&mut [u8])->Result<(),Error>,
        read_retained:impl FnMut(u64,&mut [u8])->Result<(),Error>)
        ->Result<BoundBootRecord,Error>{
        let mut gate=PhysicalReversal{retention,receipt,coordinator};
        self.publish_reverted_with_evidence(reloc,pool,root,key,&mut gate,evidence,restore_approval,
            start_bytes,failure_unit,io,read_installed,read_retained)
    }

    /// Same terminal writer with the logical restore and coordinator
    /// records. PairVerified must already be selected with its approval.
    pub fn publish_archived_reverted_multiplexed<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,
        R:NvDigest,U:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey,
        auxiliary:&mut auxiliary::Auxiliary<'_,R,U>,evidence:&ReversalEvidence<'_>,
        restore_approval:[u8;32],start_bytes:u64,failure_unit:u64,
        io:&mut impl soso_update_core::txn::native_publish::DecisionIo,
        read_installed:impl FnMut(u64,&mut [u8])->Result<(),Error>,
        read_retained:impl FnMut(u64,&mut [u8])->Result<(),Error>)
        ->Result<BoundBootRecord,Error>{
        self.publish_reverted_with_evidence(reloc,pool,root,key,&mut restore::MultiplexedReversal(auxiliary),
            evidence,restore_approval,start_bytes,failure_unit,io,read_installed,read_retained)
    }

    fn publish_reverted_with_evidence<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey,
        gate:&mut impl TerminalEvidence,evidence:&ReversalEvidence<'_>,
        restore_approval:[u8;32],start_bytes:u64,failure_unit:u64,
        io:&mut impl soso_update_core::txn::native_publish::DecisionIo,
        mut read_installed:impl FnMut(u64,&mut [u8])->Result<(),Error>,
        mut read_retained:impl FnMut(u64,&mut [u8])->Result<(),Error>)
        ->Result<BoundBootRecord,Error>{
        use soso_update_core::txn::{bootrec::BootLayout,native_publish::{BoundPublication,BoundSession}};
        let result=(||{
            if start_bytes%4096!=0 || !BootLayout::Native.independent_slots(start_bytes,failure_unit){
                return Err(Error::Authentication);
            }
            let before=io.read_image().map_err(|_|Error::Authentication)?;
            if before!=evidence.boot{return Err(Error::Authentication);}
            let history=self.current(pool)?;
            let e=*history.entries.last().ok_or(Error::Authentication)?;
            let a=e.archive.ok_or(Error::Authentication)?;
            let p=e.prepared.ok_or(Error::Authentication)?;
            let completed=e.restored_journal.ok_or(Error::Authentication)?;
            let binding=self.recover_archived_binding(pool,key,evidence,&mut read_retained)?;
            let current=binding.selected_decision().clone();
            if current.decision().decision==Decision::Revertido{
                // Read-only retry after response loss, including after
                // the inventory close, with fresh terminal evidence.
                gate.reverted(self,reloc,pool,root,key,a.predecessor,&binding,restore_approval,
                    p.exclusion,&mut read_installed)?;
                if io.read_image().map_err(|_|Error::Authentication)?!=before ||
                    self.current(pool)?!=history{return Err(Error::Authentication);}
                return Ok(current);
            }
            if e.terminal.is_some() || current.decision().decision!=Decision::Revertir{
                return Err(Error::Authentication);
            }
            if gate.pair_verified(self,reloc,pool,root,key,&binding,restore_approval,
                &mut read_installed)?!=completed.root{
                return Err(Error::Authentication);
            }
            let plain=load(&self.context,pool,key,&e,a)?;
            let b=Bundle::decode(&plain)?;
            let j=b.completed()?;
            if digest(&j.format())!=completed.digest{return Err(Error::Authentication);}
            let raw=zeroize::Zeroizing::new(j.format());
            let mut copies=[None,None];copies[(j.seq%2) as usize]=Some(raw.as_slice());
            let old=j.kernel_anterior.as_ref().ok_or(Error::Authentication)?;
            let slots=validate_floor(self.context.config.request,self.context.config.floor)?.slots();
            let certified={
                let (mut device,mut authority)=reloc.attach_pooled(pool,root)?;
                let mut storage=Storage::attach_current(&mut device,&mut authority)?;
                let identity=sosofs::permissions::Identity{uid:0,gid:0,groups:&[]};
                let mut view=ReadView::open(&mut storage,&mut authority,key,identity,1,slots)
                    .map_err(|_|Error::Authentication)?;
                let release=view.ota_record("/etc/soso-release",MAX_RECORD)
                    .map_err(|_|Error::Authentication)?.ok_or(Error::Authentication)?;
                let images=view.ota_inventory().map_err(|_|Error::Authentication)?;
                let read=|path:&str,max:u64|match images.get(path){
                    None=>Ok(None),
                    Some(image) if image.content.size<=max=>Ok(Some(image.clone())),
                    _=>Err(()),
                };
                let plan=BoundPublication::prepare_revert_complete(&before,copies,&current,
                    b.parts[1],b.parts[2],b.parts[3],&release,old,read,start_bytes,failure_unit)
                    .map_err(|_|Error::Authentication)?;
                plan.certify_pair(&release,old,read).map_err(|_|Error::Authentication)?
            };
            let next=certified.prospective_record().clone();
            if root.current()?!=completed.root || self.current(pool)?!=history{return Err(Error::Authentication);}
            BoundSession::default().publish(&certified,io).map_err(|_|Error::Authentication)?;
            let after=io.read_image().map_err(|_|Error::Authentication)?;
            if BoundBootRecord::pick(&after).map_err(|_|Error::Authentication)?!=next{
                return Err(Error::Authentication);
            }
            let fresh=ReversalEvidence{boot:&after,pair:evidence.pair,esp:evidence.esp,
                esp_guid:evidence.esp_guid,exclusion_policy:evidence.exclusion_policy};
            let binding=self.recover_archived_binding(pool,key,&fresh,&mut read_retained)?;
            gate.reverted(self,reloc,pool,root,key,a.predecessor,&binding,restore_approval,
                p.exclusion,&mut read_installed)?;
            if self.current(pool)?!=history{return Err(Error::Authentication);}
            Ok(next)
        })();if result.is_err(){self.fenced=true;reloc.fenced=true;io.fence_uncertain();}result
    }

    /// Reconstruct Binding without the original root. Fresh EFI/pair
    /// and retained kernel are required. Only the selected inventory
    /// journal (initial or completed) is reconstructed; the caller
    /// cannot supply terminal journal bytes.
    pub fn recover_archived_binding(&mut self,pool:&mut impl RegistryPool,key:&DataKey,
        evidence:&ReversalEvidence<'_>,
        read_retained:impl FnMut(u64,&mut [u8])->Result<(),Error>)->Result<Binding,Error>{
        let result=(||{
            let history=self.current(pool)?;
            let e=history.entries.last().ok_or(Error::Authentication)?;
            let plain=load(&self.context,pool,key,e,e.archive.ok_or(Error::Authentication)?)?;
            let b=Bundle::decode(&plain)?;
            if b.esp!=evidence.esp || b.policy!=evidence.exclusion_policy ||
                b.parts[7]!=evidence.esp_guid.as_bytes(){return Err(Error::Authentication);}
            let terminal=e.restored_journal.is_some();
            let j=if let Some(selected)=e.restored_journal{
                let j=b.completed()?;
                if digest(&j.format())!=selected.digest{return Err(Error::Authentication);}
                j
            }else{b.initial()?};
            let bytes=zeroize::Zeroizing::new(j.format());
            let raw=bytes.as_slice();
            let mut copies=[None,None];copies[(j.seq%2) as usize]=Some(raw);
            let binding=Binding::from_durable(evidence.boot,copies,evidence.pair,b.parts[1],
                b.parts[2],b.parts[3],b.esp,e.transaction.release,read_retained)?;
            b.check_binding(e.prepared.ok_or(Error::Authentication)?,&binding,terminal)?;
            if self.current(pool)?!=history{return Err(Error::Authentication);}
            Ok(binding)
        })();if result.is_err(){self.fenced=true;}result
    }
}

#[cfg(test)]
mod tests{
    use super::*;
    use soso_update_core::txn::{TxnId,journal::{Entrada,Accion}};
    #[test]
    fn detached_archive_roundtrips_and_reconstructs_only_canonical_reverted_journal(){
        let mut journal=A2Journal::nuevo(TxnId::from_manifest(b"fixture"),"1.1.0","1.0.0");
        journal.estado=TxnState::Revirtiendo;journal.seq=9;
        journal.kernel_nuevo=Some(Contenido::de(b"new kernel"));
        journal.kernel_anterior=Some(Contenido::de(b"old kernel"));
        journal.entradas.push(Entrada{accion:Accion::Crear,progreso:Progreso::Aplicado,
            path:"bin/app".into(),nuevo:Some(Contenido::de(b"new")),respaldo:None});
        journal.entradas.push(Entrada{accion:Accion::Borrar,progreso:Progreso::Respaldado,
            path:"bin/old".into(),nuevo:None,respaldo:Some(Contenido::de(b"old"))});
        let raw=journal.format();
        let boot=alloc::vec![0;NATIVE_BOOTREC_SIZE];
        let pair=alloc::vec![0;kernel_pair::IMAGE_SIZE];
        // Codec test only; zero EFI and pair images are NOT valid
        // evidence and cannot pass check_binding/from_durable.
        let b=Bundle{esp:[1;32],policy:[2;32],binding:[3;32],
            parts:[&raw,b"manifest",b"publisher",b"metadata",b"point",&boot,&pair,b"esp",&[],&[]]};
        let bytes=b.encode().unwrap();
        let decoded=Bundle::decode(&bytes).unwrap();
        assert_eq!(decoded.initial().unwrap(),journal);
        assert_eq!(decoded.encode().unwrap().as_slice(),bytes.as_slice());
        let mut candidate=Bundle::decode(&bytes).unwrap();
        candidate.parts[8]=&boot;
        assert!(candidate.encode().is_err());
        candidate.parts[9]=&pair;
        let prospective=candidate.encode().unwrap();
        let recovered=Bundle::decode(&prospective).unwrap();
        assert_eq!(recovered.parts[8],boot.as_slice());
        assert_eq!(recovered.parts[9],pair.as_slice());
        let mut incompatible=prospective.to_vec();
        incompatible[..8].copy_from_slice(b"SOSOAR01");
        assert!(Bundle::decode(&incompatible).is_err());
        let completed=decoded.completed().unwrap();
        assert_eq!(completed.estado,TxnState::Revertido);
        assert_eq!(completed.seq,12);
        assert!(completed.entradas.iter().all(|e|e.progreso==Progreso::Restaurado));
        assert_eq!(completed.kernel_nuevo,journal.kernel_nuevo);
        assert!(Bundle::decode(&bytes[..bytes.len()-1]).is_err());
        let mut bad=bytes.to_vec();bad[104..112].copy_from_slice(&u64::MAX.to_le_bytes());
        assert!(Bundle::decode(&bad).is_err());
        bad=bytes.to_vec();bad.push(0);
        assert!(Bundle::decode(&bad).is_err());
        let key=DataKey::generate([4;16],[5;32],1).unwrap();
        let other=DataKey::generate([4;16],[5;32],1).unwrap();
        let ctx=[6;32];
        let ciphertext=crate::block::seal_ota_archive(&key,ctx,&bytes).unwrap();
        let hash=digest(&ciphertext);
        let reopened=crate::block::open_ota_archive(&key,ctx,hash,&ciphertext).unwrap();
        assert_eq!(reopened.as_slice(),bytes.as_slice());
        assert!(crate::block::open_ota_archive(&other,ctx,hash,&ciphertext).is_err());
        assert!(crate::block::open_ota_archive(&key,[7;32],hash,&ciphertext).is_err());
        let mut forged=ciphertext.clone();forged[52]^=1;
        assert!(crate::block::open_ota_archive(&key,ctx,hash,&forged).is_err());
        assert!(crate::block::open_ota_archive(&key,ctx,digest(&forged),&forged).is_err());
        let fresh=crate::block::seal_ota_archive(&key,ctx,&bytes).unwrap();
        assert_ne!(fresh,ciphertext);
    }
}
