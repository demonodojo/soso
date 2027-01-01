//! Physical placement of the single auxiliary OTA selector, and the
//! session which opens it with everything else an operation needs.
//! Its TPM index and slot pair are provisioned once per installation,
//! never per update. Recovering its credential from custody, approving
//! each plan and writing firmware all belong to the caller.
use super::*;
use crate::nv_checkpoint::Slots;
use relocation::inventory::auxiliary::Auxiliary;

#[derive(Clone,Debug)]
pub struct Selector{
    pub authority:AuthorityPlacement,
}
impl Selector{
    /// Bound to one exact approved inventory placement: the selector
    /// commits to that inventory and is useless with any other.
    pub fn commitment(&self,profile:&Profile,inventory:&Placement,authorized_inventory:[u8;32])
        ->Result<[u8;32],Error>{
        if authorized_inventory==[0;32] || inventory.commitment(profile)?!=authorized_inventory{
            return Err(Error::Authentication);
        }
        let pin=profile.commitment()?;
        let p=&self.authority;
        let binding=check_extra(profile,pin,p,Domain::OtaAuxiliary,&[&inventory.authority])?;
        use sha2::{Digest,Sha256};
        let mut h=Sha256::new();
        h.update(b"soso installed Primary OTA auxiliary selector placement v1\0");
        h.update(pin);h.update(authorized_inventory);h.update(binding);
        h.update(p.slot_start.to_le_bytes());h.update(p.initial);
        Ok(h.finalize().into())
    }
    pub fn check<N:NvDigest>(&self,profile:&Profile,inventory:&Placement,
        authorized_inventory:[u8;32],authorized:[u8;32],client:&N)->Result<(),Error>{
        if authorized==[0;32] ||
            self.commitment(profile,inventory,authorized_inventory)?!=authorized ||
            client.domain()!=Domain::OtaAuxiliary ||
            client.binding()!=self.authority.definition.binding()?{
            return Err(Error::Authentication);
        }
        Ok(())
    }
}

/// Work over one open session. Nothing it borrows can outlive the lease.
pub trait SessionConsumer{
    type Output;
    fn consume<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,N:NvDigest,S:Slots,
        R:NvDigest,U:Slots>(&mut self,inventory:&mut Inventory<'_,N,S>,
        location:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,
        selector:&mut Auxiliary<'_,R,U>,key:&DataKey)->Result<Self::Output,Error>;
}

impl Profile{
    /// Open the baseline, the inventory and the auxiliary selector under
    /// one disjoint DeviceLease. The inventory must already be selected.
    /// The selector may still be unused: only its explicit genesis, or a
    /// record approved by the caller, changes that.
    pub fn with_ota_session<D:BlockDevice,N:NvDigest,I:NvDigest,R:NvDigest,C:SessionConsumer>(
        &self,device:&mut D,observed_device:[u8;32],authorized_profile:[u8;32],
        clients:&mut [N;7],key:&DataKey,placement:&Placement,authorized_placement:[u8;32],
        inventory_nv:&mut I,selector:&Selector,authorized_selector:[u8;32],
        selector_nv:&mut R,consumer:&mut C)->Result<C::Output,Error>{
        self.check(observed_device,authorized_profile,clients)?;
        placement.check(self,authorized_placement,inventory_nv)?;
        selector.check(self,placement,authorized_placement,authorized_selector,selector_nv)?;
        let extra=core::array::from_fn::<_,8,_>(|i|(match i{
            6=>placement.authority.slot_start,
            7=>selector.authority.slot_start,
            _=>self.authorities[i+1].slot_start,
        },2));
        let mut lease=DeviceLease::new(device,self.geometry.device_blocks())
            .map_err(|_|Error::Authentication)?;
        let (region,mut mr,regions)=lease.split_primary(self.geometry,&extra)
            .map_err(|_|Error::Authentication)?;
        let [mut rr,mut lr,mut tr,mut gr,mut qr,mut role_region,mut ir,mut xr]=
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
        let mut xs=BlockSlots::new(&mut xr)?;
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
        let inventory_binding=placement.authority.definition.binding()?;
        let mut inventory=Inventory::new(nv_checkpoint::Journal::new(inventory_nv,&mut is,
            Domain::OtaInventory,inventory_binding)?,self)?;
        let mut auxiliary=Auxiliary::new(nv_checkpoint::Journal::new(selector_nv,&mut xs,
            Domain::OtaAuxiliary,selector.authority.definition.binding()?)?,self,inventory_binding)?;
        let slots=validate_floor(self.config.request,self.config.floor)?.slots();
        macro_rules! verify_baseline{
            ()=>{{
                let (mut device,mut authority)=baseline.open_primary_role_guarded(
                    &mut location,&mut pool,&mut root,key,&mut grant,self.authorities[4].initial,
                    &mut reclaim,self.authorities[5].initial,&mut role,self.authorities[6].initial)?;
                let mut storage=Storage::attach_current(&mut device,&mut authority)?;
                storage.verify_current(key,slots)?;
                if authority.current()?!=storage.active_pin{return Err(Error::Authentication);}
            }}
        }
        verify_baseline!();
        inventory.current(&mut pool)?;
        let output=consumer.consume(&mut inventory,&mut location,&mut pool,&mut root,&mut auxiliary,key)?;
        verify_baseline!();
        pool.audit().map_err(|_|Error::Authentication)?;
        Ok(output)
    }
}
