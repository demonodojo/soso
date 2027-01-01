//! Offline OTA inventory boundary for an authenticated installed
//! Primary profile. No automatic discovery, root writer, raw client
//! import, ESP write or firmware/boot permission.
//! The caller independently authenticates the placement and holds
//! exclusive physical, TPM, custody and consumer leases throughout.
use super::*;
pub mod selector;
use relocation::inventory::{Inventory,History,Transaction,Transition,TransitionPlan};

/// Admit one more authority than the seven of the baseline: same TPM and
/// device, its own index, and a slot pair outside the pool and away from
/// every slot of the baseline and of `others`, which are already admitted.
fn check_extra(profile:&Profile,pin:[u8;32],p:&AuthorityPlacement,domain:Domain,
    others:&[&AuthorityPlacement])->Result<[u8;32],Error>{
    let [pool,_]=profile.geometry.ranges();
    let end=p.slot_start.checked_add(2).ok_or(Error::InvalidContext)?;
    let binding=p.definition.binding()?;
    if !profile.config.is_direct() || p.definition.domain!=domain ||
        p.definition.device!=profile.config.request.device ||
        p.definition.tpm_identity!=profile.authorities[0].definition.tpm_identity ||
        p.initial==[0;32] || end>profile.geometry.device_blocks() ||
        (p.slot_start<pool.0+pool.1 && pool.0<end) ||
        [pin,profile.device,profile.config.pool,profile.config.binding()?,
            profile.config.request.binding,profile.transaction,[0;32]].contains(&binding){
        return Err(Error::Authentication);
    }
    let mut definitions=Vec::new();
    definitions.try_reserve_exact(DOMAINS.len()+others.len()+1).map_err(|_|Error::InvalidContext)?;
    for q in profile.authorities.iter().chain(others.iter().copied()){
        if (p.slot_start<q.slot_start+2 && q.slot_start<end) || q.definition.binding()?==binding{
            return Err(Error::Authentication);
        }
        definitions.push(q.definition.clone());
    }
    definitions.push(p.definition.clone());
    validate_independent_definitions(&definitions)?;
    Ok(binding)
}

/// One additional persistent selector, outside the payload pool and
/// baseline journal slots. It is not a new index per OTA operation.
#[derive(Clone,Debug)]
pub struct Placement{
    pub authority:AuthorityPlacement,
}
impl Placement{
    pub fn commitment(&self,profile:&Profile)->Result<[u8;32],Error>{
        let pin=profile.commitment()?;
        let p=&self.authority;
        let binding=check_extra(profile,pin,p,Domain::OtaInventory,&[])?;
        use sha2::{Digest,Sha256};
        let mut h=Sha256::new();
        h.update(b"soso installed Primary OTA inventory placement v1\0");
        h.update(pin);h.update(binding);h.update(p.slot_start.to_le_bytes());h.update(p.initial);
        Ok(h.finalize().into())
    }
    pub fn check<N:NvDigest>(&self,profile:&Profile,authorized:[u8;32],client:&N)
        ->Result<(),Error>{
        if authorized==[0;32] || self.commitment(profile)?!=authorized ||
            client.domain()!=Domain::OtaInventory ||
            client.binding()!=self.authority.definition.binding()?{
            return Err(Error::Authentication);
        }
        Ok(())
    }
}

/// No phase can apply rootfs changes or publish EFI. A later trusted
/// coordinator must authenticate transaction authorities and the release
/// before approving Begin; a candidate is not a signing oracle.
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum Phase{
    PreviewGenesis,
    Initialize{authorized:[u8;32]},
    Inspect,
    InspectRecovery,
    PreviewBegin{transaction:[u8;32],release:[u8;32],authorities:[[u8;32];5]},
    Begin{transaction:Transaction,plan:TransitionPlan,authorized:[u8;32]},
}
#[derive(Clone,Debug,PartialEq,Eq)]
pub enum ResultState{
    Genesis([u8;32]),
    Status{root:RootPin,history:History},
    Recovery(relocation::inventory::recovery::Status),
    Candidate{transaction:Transaction,plan:TransitionPlan,commitment:[u8;32]},
}
impl Profile{
    /// Open the exact Primary map, the baseline guarded catalog and
    /// the separately approved inventory placement under one disjoint
    /// DeviceLease. The new client is recovered independently from the
    /// baseline seven by the independently authorized custody extension.
    pub fn ota_inventory_phase<D:BlockDevice,N:NvDigest,I:NvDigest>(
        &self,device:&mut D,observed_device:[u8;32],authorized_profile:[u8;32],
        clients:&mut [N;7],key:&DataKey,placement:&Placement,authorized_placement:[u8;32],
        inventory_nv:&mut I,phase:Phase)->Result<ResultState,Error>{
        self.check(observed_device,authorized_profile,clients)?;
        placement.check(self,authorized_placement,inventory_nv)?;
        let p=&placement.authority;
        let extra=core::array::from_fn::<_,7,_>(|i|
            if i==6{(p.slot_start,2)}else{(self.authorities[i+1].slot_start,2)});
        let mut lease=DeviceLease::new(device,self.geometry.device_blocks())
            .map_err(|_|Error::Authentication)?;
        let (region,mut mr,regions)=lease.split_primary(self.geometry,&extra)
            .map_err(|_|Error::Authentication)?;
        let [mut rr,mut lr,mut tr,mut gr,mut qr,mut role_region,mut ir]=
            regions.try_into().map_err(|_|Error::InvalidContext)?;
        let [map_nv,root_nv,location_nv,retention_nv,grant_nv,reclaim_nv,role_nv]=clients;
        let mut ms=BlockSlots::new(&mut mr)?;
        let mut rs=BlockSlots::new(&mut rr)?;
        let mut ls=BlockSlots::new(&mut lr)?;
        let mut ts=BlockSlots::new(&mut tr)?;
        let mut gs=BlockSlots::new(&mut gr)?;
        let mut qs=BlockSlots::new(&mut qr)?;
        let mut os=BlockSlots::new(&mut role_region)?;
        let mut is=BlockSlots::new(&mut ir)?;
        macro_rules! journal{
            ($nv:ident,$slots:ident,$i:expr)=>{
                nv_checkpoint::Journal::new($nv,&mut $slots,DOMAINS[$i],
                    self.authorities[$i].definition.binding()?)?
            }
        }
        let map=crate::nv_dynamic::Authority::new(journal!(map_nv,ms,0),self.device,
            self.config.pool,self.geometry.data_start(),self.geometry.data_blocks())
            .map_err(|_|Error::Authentication)?;
        let mut pool=Primary::open_leased(region,map,self.device,self.config.pool,
            self.geometry.device_blocks(),self.geometry.data_start(),self.geometry.data_blocks())
            .map_err(|_|Error::Authentication)?;
        let mut root=crate::nv_root::Authority::new(journal!(root_nv,rs,1),
            crate::nv_root::Config{request:self.config.request,initial:self.authorities[1].initial})?;
        let mut location=Relocation::new(journal!(location_nv,ls,2),self.config)?;
        let mut baseline=Retention::new(journal!(retention_nv,ts,3),self.config,self.transaction)?;
        let mut grant=journal!(grant_nv,gs,4);
        let mut reclaim=journal!(reclaim_nv,qs,5);
        let mut role=journal!(role_nv,os,6);
        let mut inventory=Inventory::new(nv_checkpoint::Journal::new(inventory_nv,&mut is,
            Domain::OtaInventory,p.definition.binding()?)?,self)?;
        let slots=validate_floor(self.config.request,self.config.floor)?.slots();
        macro_rules! verify_baseline{
            ()=>{
                {
                    let (mut device,mut authority)=baseline.open_primary_role_guarded(
                        &mut location,&mut pool,&mut root,key,&mut grant,self.authorities[4].initial,
                        &mut reclaim,self.authorities[5].initial,&mut role,self.authorities[6].initial)?;
                    let mut storage=Storage::attach_current(&mut device,&mut authority)?;
                    storage.verify_current(key,slots)?;
                    if authority.current()?!=storage.active_pin{return Err(Error::Authentication);}
                }
            }
        }
        verify_baseline!();
        let current=root.current()?;
        let output=match phase{
            Phase::PreviewGenesis|Phase::Initialize{..}=>{
                // Genesis is provisioned at the exact retained baseline,
                // never reconstructed after OTA history is lost.
                let saved=baseline.recover(&mut location,&mut pool,&mut root,key)?;
                if saved.anchor.root!=current{return Err(Error::Authentication);}
                let expected=inventory.preview_genesis(&mut pool,p.initial)?;
                match phase{
                    Phase::PreviewGenesis=>ResultState::Genesis(expected),
                    Phase::Initialize{authorized}=>{
                        if authorized!=expected{return Err(Error::Authentication);}
                        inventory.initialize(&mut pool,p.initial,authorized)?;
                        ResultState::Status{root:current,history:inventory.current(&mut pool)?}
                    },
                    _=>return Err(Error::Authentication),
                }
            },
            Phase::Inspect=>ResultState::Status{root:current,history:inventory.current(&mut pool)?},
            Phase::InspectRecovery=>ResultState::Recovery(inventory.recovery_status(
                &mut location,&mut pool,&mut root,key)?),
            Phase::PreviewBegin{transaction,release,authorities}=>{
                let anchor=location.ota_anchor(&mut pool,&mut root,key,transaction,current)?;
                let transaction=Transaction{anchor,release,authorities};
                let (plan,commitment)=inventory.preview(&mut pool,Transition::Begin(transaction))?;
                ResultState::Candidate{transaction,plan,commitment}
            },
            Phase::Begin{transaction,plan,authorized}=>{
                let history=inventory.publish(&mut location,&mut pool,&mut root,key,
                    Transition::Begin(transaction),plan,authorized)?;
                ResultState::Status{root:current,history}
            },
        };
        if let ResultState::Status{history,..}=&output{
            if let Some(last)=history.entries().last(){
                let floor=last.terminal.map_or_else(||last.restored_journal.map_or_else(
                    ||last.archive.map_or(last.trial.map_or(last.prepared.map_or(last.transaction.anchor.root,|p|p.root),|t|t.root),|a|a.predecessor),
                    |j|j.root),|t|t.root);
                let actual=location.ota_anchor(&mut pool,&mut root,key,
                    last.transaction.anchor.transaction,current)?;
                if actual.location!=last.transaction.anchor.location ||
                    current.generation<floor.generation ||
                    (current.generation==floor.generation && current!=floor){
                    return Err(Error::Authentication);
                }
            }
        }
        verify_baseline!();
        if root.current()?!=current{return Err(Error::Authentication);}
        pool.audit().map_err(|_|Error::Authentication)?;
        Ok(output)
    }
}
