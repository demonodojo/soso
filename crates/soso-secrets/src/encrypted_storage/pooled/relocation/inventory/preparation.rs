//! Persistent admission of the prepared root, before application.
//! No EFI publication or application authority is granted here.
use super::*;
use crate::encrypted_storage::read_view::ReadView;
use soso_update_core::{sha256,txn::{
    TxnState,bootrec::{BoundBootRecord,Decision},journal::{Journal as A2Journal,Progreso},
    history::{BASE,MAX_RECORD},punto::Punto,
    native_apply::{NATIVE_MANIFEST_NAME,NATIVE_RELEASE_METADATA_NAME,NATIVE_TRANSACTION_METADATA_NAME},
    metadata::release::verify_application_inventory,
}};

/// Independent maintenance authority supplies the certified ESP identity
/// and exclusion policy. This is a prospective Armado candidate, not an
/// observation that EFI has already selected it.
pub struct Evidence<'a>{
    pub bound:&'a BoundBootRecord,
    pub esp_guid:&'a str,
    pub exclusion:[u8;32],
}
fn exclusion(e:&Evidence<'_>)->Result<[u8;32],Error>{
    if e.esp_guid.is_empty() || e.exclusion==[0;32]{return Err(Error::Authentication);}
    use sha2::{Digest,Sha256};
    let mut h=Sha256::new();
    h.update(b"soso Primary OTA preparation exclusion v1\0");
    h.update(digest(e.esp_guid.as_bytes()));h.update(e.exclusion);
    Ok(h.finalize().into())
}

impl<N:NvDigest,S:Slots> Inventory<'_,N,S>{
    /// Reconstruct the historical inventory from the selected retained
    /// allocation, and inspect the actual staged root. Before admitting
    /// it, every managed image must still be the historical image.
    /// No caller-supplied inventory map is trusted.
    pub fn verified_preparation<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,R:NvDigest,U:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey,
        retention:&mut Retention<'_,R,U>,evidence:&Evidence<'_>)
        ->Result<Prepared,Error>{
        let result=(||{
            let history=self.current(pool)?;
            let e=history.pending().ok_or(Error::Authentication)?;
            let transaction=e.transaction;
            let bound=evidence.bound;let decision=bound.decision();
            if decision.decision!=Decision::Armado || decision.id.0!=transaction.anchor.transaction ||
                bound.release_metadata_digest()!=transaction.release{
                return Err(Error::Authentication);
            }
            let retained=e.retained.ok_or(Error::Authentication)?;
            self.verify_retention(reloc,pool,root,key,retention,e,retained)?;
            let live=root.current()?;
            if live.generation<=retained.anchor.root.generation{return Err(Error::Authentication);}
            let anchor=OtaAnchor{root:live,..transaction.anchor};
            reloc.verify_ota_anchor(pool,root,key,anchor,anchor.commitment()?)?;
            let slots=validate_floor(self.context.config.request,self.context.config.floor)?.slots();
            let identity=sosofs::permissions::Identity{uid:0,gid:0,groups:&[]};
            let before={
                let (mut device,mut historical)=retention.open(reloc,pool,root,key)?;
                let mut storage=Storage::attach_current(&mut device,&mut historical)?;
                let mut view=ReadView::open(&mut storage,&mut historical,key,identity,1,slots)
                    .map_err(|_|Error::Authentication)?;
                view.ota_inventory().map_err(|_|Error::Authentication)?
            };
            let (sequence,point)={
                let (mut device,mut authority)=reloc.attach_pooled(pool,root)?;
                let mut storage=Storage::attach_current(&mut device,&mut authority)?;
                let mut view=ReadView::open(&mut storage,&mut authority,key,identity,1,slots)
                    .map_err(|_|Error::Authentication)?;
                let base=alloc::format!("{BASE}/{}",decision.dir);
                let mut read=|name:&str|view.ota_record(&alloc::format!("{base}/{name}"),MAX_RECORD)
                    .map_err(|_|Error::Authentication);
                let a=read("diario.0")?;let b=read("diario.1")?;
                let j=A2Journal::pick_native([a.as_deref(),b.as_deref()]).map_err(|_|Error::Authentication)?;
                if !matches!(j.estado,TxnState::Preparado|TxnState::Armado) ||
                    j.entradas.iter().any(|e|e.progreso!=Progreso::Respaldado){
                    return Err(Error::Authentication);
                }
                let manifest=read(NATIVE_MANIFEST_NAME)?.ok_or(Error::Authentication)?;
                let release=read(NATIVE_RELEASE_METADATA_NAME)?.ok_or(Error::Authentication)?;
                let metadata=read(NATIVE_TRANSACTION_METADATA_NAME)?.ok_or(Error::Authentication)?;
                let point=read("punto.rec")?.ok_or(Error::Authentication)?;
                Punto::parse(&point).map_err(|_|Error::Authentication)?
                    .validar_inventario_nativo(&j,evidence.esp_guid).map_err(|_|Error::Authentication)?;
                let actual=view.ota_inventory().map_err(|_|Error::Authentication)?;
                verify_application_inventory(bound,&j,&manifest,&release,&metadata,&before,&actual)
                    .map_err(|_|Error::Authentication)?;
                (j.seq,sha256(&point))
            };
            let p=Prepared{root:live,sequence,decision:sha256(&bound.format().map_err(|_|Error::Authentication)?),
                point,exclusion:exclusion(evidence)?};
            if e.prepared.is_some_and(|old|old!=p){return Err(Error::Authentication);}
            self.verify_retention(reloc,pool,root,key,retention,e,retained)?;
            reloc.verify_ota_anchor(pool,root,key,anchor,anchor.commitment()?)?;
            if self.current(pool)?!=history{return Err(Error::Authentication);}
            Ok(p)
        })();if result.is_err(){self.fenced=true;}result
    }

    /// Re-run the observation at publication, under the same exclusive
    /// leases. Requires separate authorization of the exact inventory
    /// successor. An already selected identical record is read-only.
    pub fn publish_preparation<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,R:NvDigest,U:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey,
        retention:&mut Retention<'_,R,U>,evidence:&Evidence<'_>,
        plan:TransitionPlan,authorized:[u8;32])->Result<History,Error>{
        let p=self.verified_preparation(reloc,pool,root,key,retention,evidence)?;
        self.publish_inner(reloc,pool,root,key,Transition::Prepare(p),plan,authorized)
    }
}
