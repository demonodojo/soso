//! Explicit offline migration of an existing encrypted catalog from
//! a reserved raw range to the common pool. The independent location
//! NV selects the only writable incarnation. The caller must enforce
//! check_raw/attach_pooled at ALL mount paths, hold physical/index
//! leases and independently authenticate the raw source range. Never
//! mount both; never reclaim the source merely because a copy exists.
//! Not wired into installed boot or the legacy raw mount dispatcher.
use super::*;
pub mod retention;
pub mod inventory;
use crate::nv_checkpoint::{self,Checkpoint,Domain,NvDigest,Slots};
const MAGIC:&[u8;8]=b"SOSOVL01";
const DIRECT_MAGIC:&[u8;8]=b"SOSOVL02";
const BYTES:usize=200;

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct Config{
    pub source:[u8;32], // verified raw range; zero explicitly means direct pool genesis
    pub pool:[u8;32],
    pub request:GenesisRequest,
    pub guarantee:u64,
    pub floor:u64,
}
impl Config{
    pub fn is_direct(self)->bool{self.source==[0;32]}
    pub fn binding(self)->Result<[u8;32],Error>{
        validate_floor(self.request,self.floor)?;
        let r=self.request;
        if self.pool==[0;32] || self.source==self.pool ||
            r.device==[0;16] || r.binding==[0;32] || r.key_epoch==0 ||
            self.guarantee<self.floor || self.guarantee>r.physical_blocks{
            return Err(Error::InvalidContext);
        }
        use sha2::{Digest,Sha256};
        let mut h=Sha256::new();
        if self.is_direct(){h.update(b"soso encrypted direct location v1\0");}
        else{h.update(b"soso encrypted relocation v1\0");}
        h.update(self.source);h.update(self.pool);h.update(r.device);h.update(r.binding);
        h.update(r.key_epoch.to_le_bytes());h.update([r.layout as u8]);
        h.update(r.physical_blocks.to_le_bytes());h.update(self.guarantee.to_le_bytes());
        h.update(self.floor.to_le_bytes());Ok(h.finalize().into())
    }
    fn check_root(self,pin:RootPin)->Result<(),Error>{
        let r=self.request;
        if pin.device!=r.device || pin.binding!=r.binding || pin.key_epoch!=r.key_epoch ||
            pin.generation==0 || pin.digest==[0;32]{return Err(Error::Authentication);}
        Ok(())
    }
    // A staged migration must not be visible to the ordinary fresh
    // pooled attach API while NV still selects the frozen raw source.
    fn relocation_owner(self)->Result<[u8;32],Error>{
        use sha2::{Digest,Sha256};
        let mut h=Sha256::new();
        if self.is_direct(){h.update(b"soso direct location catalog owner v1\0");}
        else{h.update(b"soso relocating catalog owner v1\0");}
        h.update(self.binding()?);Ok(h.finalize().into())
    }
    pub(super) fn check_allocation(self,a:EncryptedAllocation)->Result<(),Error>{
        if a.pool!=self.pool || a.owner!=self.relocation_owner()? || a.birth==0 ||
            a.volume==0 || a.blocks!=self.request.physical_blocks ||
            a.guarantee!=self.guarantee || a.floor!=self.floor{return Err(Error::Authentication);}
        Ok(())
    }
}

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
struct Selection{root:RootPin,allocation:Option<EncryptedAllocation>}
impl Selection{
    fn checkpoint(self,config:Config)->Result<Checkpoint,Error>{
        config.check_root(self.root)?;
        let mut p=alloc::vec![0;BYTES];
        if config.is_direct(){
            if self.allocation.is_none() || self.root.generation!=1{return Err(Error::Authentication);}
            p[..8].copy_from_slice(DIRECT_MAGIC);
        }else{p[..8].copy_from_slice(MAGIC);}
        p[8..40].copy_from_slice(&config.binding()?);
        let revision=if !config.is_direct() && self.allocation.is_some(){2u64}else{1u64};
        p[40..48].copy_from_slice(&revision.to_le_bytes());
        p[48..56].copy_from_slice(&self.root.generation.to_le_bytes());
        p[56..88].copy_from_slice(&self.root.digest);
        if let Some(a)=self.allocation{
            config.check_allocation(a)?;
            p[88..120].copy_from_slice(&a.pool);p[120..152].copy_from_slice(&a.owner);
            for (i,n) in [a.birth,a.volume,a.blocks,a.floor,a.guarantee].into_iter().enumerate(){
                p[152+i*8..160+i*8].copy_from_slice(&n.to_le_bytes());
            }
        }
        Ok(Checkpoint{revision,payload:p})
    }
    fn decode(config:Config,c:&Checkpoint)->Result<Self,Error>{
        let p=&c.payload;
        if p.len()!=BYTES || &p[..8]!=if config.is_direct(){DIRECT_MAGIC}else{MAGIC}{return Err(Error::Authentication);}
        let field=|at:usize|u64::from_le_bytes(p[at..at+8].try_into().unwrap());
        let r=config.request;
        let root=RootPin{device:r.device,binding:r.binding,key_epoch:r.key_epoch,
            generation:field(48),digest:p[56..88].try_into().unwrap()};
        let allocation=match (config.is_direct(),c.revision){
            (false,1)=>None,
            (false,2)|(true,1)=>Some(EncryptedAllocation{pool:p[88..120].try_into().unwrap(),owner:p[120..152].try_into().unwrap(),
                birth:field(152),volume:field(160),blocks:field(168),floor:field(176),guarantee:field(184)}),
            _=>return Err(Error::Authentication),
        };
        let s=Self{root,allocation};
        if s.checkpoint(config)?!=*c{return Err(Error::Authentication);}
        Ok(s)
    }
}

/// Raw incarnation is frozen while relocation is possible. This
/// wrapper never exports the underlying mutable device or permits I/O
/// that could change the source after the location pin was selected.
pub struct FrozenDevice<'a,D>{device:&'a mut D}
impl<D:BlockDevice> BlockDevice for FrozenDevice<'_,D>{
    fn block_count(&self)->u64{self.device.block_count()}
    fn read_block(&mut self,n:u64,out:&mut Block)->Result<(),block_dev::BlockError>{
        out.fill(0);
        if n>=self.block_count(){return Err(block_dev::BlockError::OutOfRange);}
        self.device.invalidate_block(n);
        if self.device.read_block(n,out).is_err() || self.device.last_read_cached(){
            out.fill(0);return Err(block_dev::BlockError::Io);
        }Ok(())
    }
    fn write_block(&mut self,_:u64,_:&Block)->Result<(),block_dev::BlockError>{Err(block_dev::BlockError::Io)}
    fn flush(&mut self)->Result<(),block_dev::BlockError>{Ok(())}
}
pub struct FrozenRoot<'a,A>{authority:&'a mut A,pin:RootPin}
impl<A:RootAuthority> RootAuthority for FrozenRoot<'_,A>{
    fn current(&mut self)->Result<RootPin,Error>{
        if self.authority.current()?!=self.pin{return Err(Error::Authentication);}
        Ok(self.pin)
    }
    fn compare_exchange(&mut self,_:RootPin,_:RootPin)->Result<(),Error>{Err(Error::Authentication)}
    fn physical_floor(&mut self,root:RootCommitment,blocks:u64)->Result<u64,Error>{
        self.current()?;self.authority.physical_floor(root,blocks)
    }
}
/// One selected incarnation only. A raw result is read-only at both
/// device and root authority; a pooled result borrows the exact
/// committed classified allocation and ordinary root authority.
pub enum SelectedMount<'p,'r,P:EncryptedPool+'p,D:BlockDevice,A:RootAuthority>{
    Frozen(FrozenDevice<'p,D>,FrozenRoot<'r,A>),
    Pooled(P::Device<'p>,PooledAuthority<'r,A>),
}

/// Read-only evidence for binding a future OTA transaction to the
/// exact relocated rootfs incarnation. This is NOT a rollback point,
/// write authorization, signed manifest or proof of a retained kernel.
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct OtaAnchor{
    pub transaction:[u8;32],
    pub location:[u8;32],
    pub root:RootPin,
}
impl OtaAnchor{
    pub fn commitment(self)->Result<[u8;32],Error>{
        if self.transaction==[0;32] || self.location==[0;32] ||
            self.root.device==[0;16] || self.root.binding==[0;32] ||
            self.root.key_epoch==0 || self.root.generation==0 || self.root.digest==[0;32]{
            return Err(Error::InvalidContext);
        }
        use sha2::{Digest,Sha256};
        let mut h=Sha256::new();
        h.update(b"soso encrypted ota storage anchor v1\0");
        h.update(self.transaction);h.update(self.location);h.update(self.root.device);
        h.update(self.root.binding);h.update(self.root.key_epoch.to_le_bytes());
        h.update(self.root.generation.to_le_bytes());h.update(self.root.digest);
        Ok(h.finalize().into())
    }
}

pub struct Relocation<'a,N,S>{
    journal:nv_checkpoint::Journal<'a,N,S>,config:Config,fenced:bool,
}
impl<'a,N:NvDigest,S:Slots> Relocation<'a,N,S>{
    pub fn new(journal:nv_checkpoint::Journal<'a,N,S>,config:Config)->Result<Self,Error>{
        let binding=config.binding()?;
        if journal.domain()!=Domain::VolumeLocation || journal.binding()==binding ||
            journal.binding()==config.pool{return Err(Error::InvalidContext);}
        Ok(Self{journal,config,fenced:false})
    }
    fn selected(&mut self)->Result<(Checkpoint,Selection),Error>{
        if self.fenced{return Err(Error::Authentication);}
        let result=(||{let c=self.journal.current()?;let s=Selection::decode(self.config,&c)?;Ok((c,s))})();
        if result.is_err(){self.fenced=true;}result
    }
    /// Independently authorize reservation of a direct-location owner.
    /// Unlike ordinary pooled genesis, this owner cannot be opened via
    /// pooled::attach: the separate location selector is mandatory.
    pub fn prepare_direct_reservation(config:Config,plan:&CatalogGenesisPlan)
        ->Result<[u8;32],Error>{
        if !config.is_direct(){return Err(Error::InvalidContext);}
        use sha2::{Digest,Sha256};
        let mut h=Sha256::new();h.update(b"soso direct catalog reservation v1\0");
        h.update(config.binding()?);h.update(config.relocation_owner()?);
        h.update(plan.commitment()?);Ok(h.finalize().into())
    }

    pub fn reserve_direct<P:EncryptedPool,A:GenesisAuthority>(&mut self,pool:&mut P,
        authority:&mut A,key:&DataKey,initial:[u8;32],plan:&mut CatalogGenesisPlan,
        authorized:[u8;32],permissions:layout::InodePermissions)->Result<EncryptedAllocation,Error>{
        if self.fenced{return Err(Error::Authentication);}
        let result=(||{
            let config=self.config;
            if authorized!=Self::prepare_direct_reservation(config,plan)? ||
                pool.selector().map_err(|_|Error::Authentication)?.binding()!=config.pool{
                return Err(Error::Authentication);
            }
            let g=validate_floor(config.request,config.floor)?;
            let (_,_,records)=plan.verify(key,config.request,g.slots(),permissions)?;
            if config.floor>g.physical_blocks()-2-g.physical_cost(records)?{
                return Err(Error::InvalidContext);
            }
            self.journal.check_unused(initial)?;
            authority.authorize_empty(config.request)?;
            let owner=config.relocation_owner()?;
            if pool.snapshot().map_err(|_|Error::Authentication)?.volumes.iter()
                .any(|v|v.encrypted.is_some_and(|t|t.owner==owner)){
                return Err(Error::Authentication);
            }
            let a=pool.create_encrypted(owner,config.request.physical_blocks,config.guarantee,config.floor)
                .map_err(|_|Error::Authentication)?;
            config.check_allocation(a)?;Ok(a)
        })();if result.is_err(){self.fenced=true;}result
    }

    /// Reopen a reservation after an uncertain map publication. This
    /// read-only operation never creates a replacement incarnation.
    pub fn inspect_direct_reservation<P:EncryptedPool>(&self,pool:&P,
        plan:&CatalogGenesisPlan,authorized:[u8;32])->Result<EncryptedAllocation,Error>{
        if self.fenced || authorized!=Self::prepare_direct_reservation(self.config,plan)? ||
            pool.selector().map_err(|_|Error::Authentication)?.binding()!=self.config.pool{
            return Err(Error::Authentication);
        }
        let a=pool.encrypted_allocation(self.config.relocation_owner()?)
            .map_err(|_|Error::Authentication)?;
        self.config.check_allocation(a)?;
        if pool.encrypted_role(a).map_err(|_|Error::Authentication)?!=soso_storage_pool::EncryptedRole::Unclassified{
            return Err(Error::Authentication);
        }
        Ok(a)
    }

    /// Resolve an uncertain reservation publication only while root
    /// and location remain unused. Absence is established by an
    /// authenticated snapshot, not by treating a lookup error as absence.
    /// The caller must additionally prove an exact empty map before
    /// allowing another reservation attempt.
    pub(super) fn recover_direct_reservation<P:EncryptedPool,A:GenesisAuthority>(
        &mut self,pool:&P,authority:&mut A,key:&DataKey,initial:[u8;32],
        plan:&mut CatalogGenesisPlan,authorized:[u8;32],permissions:layout::InodePermissions)
        ->Result<Option<EncryptedAllocation>,Error>{
        if self.fenced{return Err(Error::Authentication);}
        let result=(||{
            let config=self.config;
            if authorized!=Self::prepare_direct_reservation(config,plan)? ||
                pool.selector().map_err(|_|Error::Authentication)?.binding()!=config.pool{
                return Err(Error::Authentication);
            }
            let g=validate_floor(config.request,config.floor)?;
            let (_,_,records)=plan.verify(key,config.request,g.slots(),permissions)?;
            if config.floor>g.physical_blocks()-2-g.physical_cost(records)?{
                return Err(Error::InvalidContext);
            }
            self.journal.check_unused(initial)?;
            authority.authorize_empty(config.request)?;
            let owner=config.relocation_owner()?;
            let snapshot=pool.snapshot().map_err(|_|Error::Authentication)?;
            if snapshot.volumes.iter().any(|v|v.encrypted.is_some_and(|t|t.owner==owner)){
                Ok(Some(self.inspect_direct_reservation(pool,plan,authorized)?))
            }else{Ok(None)}
        })();if result.is_err(){self.fenced=true;}result
    }

    /// Bind the independently authorized ciphertext, its exact initial
    /// root and selected allocation to the new location checkpoint.
    pub fn prepare_direct(config:Config,a:EncryptedAllocation,plan:&mut CatalogGenesisPlan,
        key:&DataKey,permissions:layout::InodePermissions)->Result<[u8;32],Error>{
        let reservation=Self::prepare_direct_reservation(config,plan)?;
        let g=validate_floor(config.request,config.floor)?;
        let (pin,_,_)=plan.verify(key,config.request,g.slots(),permissions)?;
        let c=Selection{root:pin,allocation:Some(a)}.checkpoint(config)?;
        use sha2::{Digest,Sha256};
        let mut h=Sha256::new();h.update(b"soso direct catalog location genesis v1\0");
        h.update(reservation);h.update(&c.payload);Ok(h.finalize().into())
    }

    /// Publish root first, location last. With location unused, resume
    /// only the exact independently authorized generation-one plan.
    /// With location selected, the root must already be selected too;
    /// never repair a rolled-back root or reinitialize the location.
    pub fn resume_direct<P:EncryptedPool,A:GenesisAuthority>(&mut self,pool:&mut P,
        authority:&mut A,key:&DataKey,initial:[u8;32],a:EncryptedAllocation,
        plan:&mut CatalogGenesisPlan,authorized:[u8;32],permissions:layout::InodePermissions)
        ->Result<RootPin,Error>{
        if self.fenced{return Err(Error::Authentication);}
        let result=(||{
            let config=self.config;
            if authorized!=Self::prepare_direct(config,a,plan,key,permissions)? ||
                pool.selector().map_err(|_|Error::Authentication)?.binding()!=config.pool ||
                pool.encrypted_allocation(a.owner).map_err(|_|Error::Authentication)?!=a ||
                pool.encrypted_role(a).map_err(|_|Error::Authentication)?!=soso_storage_pool::EncryptedRole::Unclassified{
                return Err(Error::Authentication);
            }
            let g=validate_floor(config.request,config.floor)?;
            let (pin,_,_)=plan.verify(key,config.request,g.slots(),permissions)?;
            let expected=Selection{root:pin,allocation:Some(a)}.checkpoint(config)?;
            let location=self.journal.current_or_unused(initial)?;
            if location.as_ref().is_some_and(|c|*c!=expected){return Err(Error::Authentication);}
            let root=authority.recover_genesis(config.request)?;
            if root.is_some_and(|p|p!=pin) || (location.is_some() && root!=Some(pin)){
                return Err(Error::Authentication);
            }
            {
                let mut dev=pool.borrow_encrypted(a).map_err(|_|Error::Authentication)?;
                let mut root=PooledAuthority{root:authority,request:config.request,allocation:a};
                if plan.resume(&mut dev,&mut root,key,config.request,g.slots(),permissions,plan.commitment()?)?!=pin{
                    return Err(Error::Authentication);
                }
            }
            if authority.current()?!=pin || self.journal.current_or_unused(initial)?!=location{
                return Err(Error::Authentication);
            }
            if location.is_none(){self.journal.initialize(initial,&expected)?;}
            if self.selected()?.0!=expected || authority.current()?!=pin{return Err(Error::Authentication);}
            Ok(pin)
        })();if result.is_err(){self.fenced=true;}result
    }

    /// Authorize an exact frozen raw root, not an arbitrary future disk
    /// image. The source must already have been authenticated by setup.
    pub fn prepare_raw(config:Config,pin:RootPin)->Result<[u8;32],Error>{
        Ok(digest(&Selection{root:pin,allocation:None}.checkpoint(config)?.payload))
    }
    pub fn initialize_raw(&mut self,initial:[u8;32],authorized:[u8;32],pin:RootPin)->Result<(),Error>{
        if self.fenced{return Err(Error::Authentication);}
        let result=(||{
            let c=Selection{root:pin,allocation:None}.checkpoint(self.config)?;
            if digest(&c.payload)!=authorized{return Err(Error::Authentication);}
            self.journal.initialize(initial,&c)?;
            if self.selected()?.0!=c{return Err(Error::Authentication);}Ok(())
        })();if result.is_err(){self.fenced=true;}result
    }
    /// Gate for raw paths while the source is frozen for relocation.
    /// No permission for subsequent raw writes is issued here.
    pub fn check_raw(&mut self,source:[u8;32],pin:RootPin)->Result<(),Error>{
        let (_,s)=self.selected()?;
        if self.config.is_direct() || source!=self.config.source || s.allocation.is_some() || s.root!=pin{
            return Err(Error::Authentication);
        }
        Ok(())
    }
    /// Stream exact ciphertext blocks from the verified frozen source.
    /// Identical blocks (including sparse zeros) need no write. Preserve
    /// all source bytes and root NV. An interrupted copy is retryable
    /// only after authenticating the raw selection again; an ambiguous
    /// location CAS fences this session until independent recovery.
    pub fn migrate<P:EncryptedPool,D:BlockDevice,A:RootAuthority>(&mut self,pool:&mut P,
        source:&mut D,source_binding:[u8;32],authority:&mut A,key:&DataKey)
        ->Result<EncryptedAllocation,Error>{
        // Preserve the streaming single-block behavior for callers
        // that have not provisioned an explicit copy memory budget.
        self.migrate_batched(pool,source,source_binding,authority,key,Self::copy_unit())
    }
    fn copy_unit()->usize{
        core::mem::size_of::<(u64,Block)>()+core::mem::size_of::<(u64,&Block)>()
    }
    /// Explicit copy memory budget for buffered ciphertext and its
    /// borrowed write descriptors. Bounds temporary storage, not volume
    /// size. A batch that cannot satisfy physical CoW headroom fails;
    /// never silently retry after an ambiguous publication.
    pub fn migrate_batched<P:EncryptedPool,D:BlockDevice,A:RootAuthority>(&mut self,pool:&mut P,
        source:&mut D,source_binding:[u8;32],authority:&mut A,key:&DataKey,copy_memory_bytes:usize)
        ->Result<EncryptedAllocation,Error>{
        if self.fenced{return Err(Error::Authentication);}
        let unit=Self::copy_unit();
        let limit=(copy_memory_bytes/unit).min(usize::try_from(self.config.request.physical_blocks)
            .unwrap_or(usize::MAX));
        if limit==0{return Err(Error::InvalidContext);}
        let mut pages:Vec<(u64,Block)>=Vec::new();
        pages.try_reserve_exact(limit).map_err(|_|Error::InvalidContext)?;
        let result=(||{
            let (old,selection)=self.selected()?;
            let config=self.config;
            let r=config.request;
            let pin=authority.current()?;
            if config.is_direct() || source_binding!=config.source || selection.allocation.is_some() ||
                selection.root!=pin || pool.selector().map_err(|_|Error::Authentication)?.binding()!=config.pool ||
                source.block_count()!=r.physical_blocks{return Err(Error::Authentication);}
            let geometry=validate_floor(r,config.floor)?;
            {
                let mut storage=Storage::attach_current(source,authority)?;
                if storage.geometry()!=geometry || storage.active.profile!=Profile::Catalog ||
                    authority.physical_floor(storage.active,r.physical_blocks)?!=config.floor{
                    return Err(Error::Authentication);
                }
                storage.verify_current(key,geometry.slots())?;
            }
            if authority.current()?!=pin{return Err(Error::Authentication);}
            let id=config.relocation_owner()?;
            let snapshot=pool.snapshot().map_err(|_|Error::Authentication)?;
            let allocation=if snapshot.volumes.iter().any(|v|v.encrypted.is_some_and(|t|t.owner==id)){
                pool.encrypted_allocation(id).map_err(|_|Error::Authentication)?
            }else{
                pool.create_encrypted(id,r.physical_blocks,config.guarantee,config.floor)
                    .map_err(|_|Error::Authentication)?
            };
            config.check_allocation(allocation)?;
            {
                let mut dest=pool.borrow_encrypted(allocation).map_err(|_|Error::Authentication)?;
                let mut n=0u64;
                while n<r.physical_blocks{
                    pages.clear();
                    while n<r.physical_blocks && pages.len()<limit{
                        let bytes=read_fresh(source,n)?;
                        if read_fresh(&mut dest,n)?!=bytes{pages.push((n,bytes));}
                        n+=1;
                    }
                    if !pages.is_empty(){
                        let mut writes=Vec::new();
                        writes.try_reserve_exact(pages.len()).map_err(|_|Error::InvalidContext)?;
                        writes.extend(pages.iter().map(|(n,page)|(*n,page)));
                        dest.write_block_batch(&writes).map_err(|_|Error::Authentication)?;
                    }
                }
                dest.flush().map_err(|_|Error::Authentication)?;
                for n in 0..r.physical_blocks{
                    if read_fresh(source,n)?!=read_fresh(&mut dest,n)?{return Err(Error::Authentication);}
                }
                let mut storage=Storage::attach(&mut dest,pin)?;
                if storage.geometry()!=geometry || storage.active.profile!=Profile::Catalog{
                    return Err(Error::Authentication);
                }
                storage.verify_current(key,geometry.slots())?;
            }
            if authority.current()?!=pin || self.selected()?.0!=old{return Err(Error::Authentication);}
            let next=Selection{root:pin,allocation:Some(allocation)}.checkpoint(config)?;
            self.journal.compare_exchange(&old,&next)?;
            if self.selected()?.0!=next{return Err(Error::Authentication);}
            Ok(allocation)
        })();if result.is_err(){self.fenced=true;}result
    }
    /// Single typed mount dispatcher for relocation-aware consumers.
    /// No fallback on a corrupt or unavailable selector. The source
    /// handle is optional after migration; it is never opened in that
    /// case. Physical source and pool leases are supplied by trusted
    /// setup. Verify the selected graph before returning either view.
    pub fn open_selected<'p,'r,P:EncryptedPool+'p,D:BlockDevice,A:RootAuthority>(
        &mut self,pool:&'p mut P,raw:Option<(&'p mut D,[u8;32])>,
        authority:&'r mut A,key:&DataKey)->Result<SelectedMount<'p,'r,P,D,A>,Error>{
        let (before,selection)=self.selected()?;
        let geometry=validate_floor(self.config.request,self.config.floor)?;
        if selection.allocation.is_some(){
            let (mut dev,mut root)=self.attach_pooled(pool,authority)?;
            {
                let mut storage=Storage::attach_current(&mut dev,&mut root)?;
                if storage.geometry()!=geometry || storage.active.profile!=Profile::Catalog{
                    return Err(Error::Authentication);
                }
                storage.verify_current(key,geometry.slots())?;
            }
            if self.selected()?.0!=before{return Err(Error::Authentication);}
            return Ok(SelectedMount::Pooled(dev,root));
        }
        if self.config.is_direct(){return Err(Error::Authentication);}
        let (source,binding)=raw.ok_or(Error::Authentication)?;
        if source.block_count()!=self.config.request.physical_blocks{return Err(Error::Authentication);}
        let pin=authority.current()?;
        self.check_raw(binding,pin)?;
        let mut dev=FrozenDevice{device:source};
        let mut root=FrozenRoot{authority,pin};
        {
            let mut storage=Storage::attach_current(&mut dev,&mut root)?;
            if storage.geometry()!=geometry || storage.active.profile!=Profile::Catalog ||
                root.physical_floor(storage.active,self.config.request.physical_blocks)?!=self.config.floor{
                return Err(Error::Authentication);
            }
            storage.verify_current(key,geometry.slots())?;
        }
        if self.selected()?.0!=before || root.current()?!=pin{return Err(Error::Authentication);}
        Ok(SelectedMount::Frozen(dev,root))
    }
    /// Verify the current pooled graph and bind it to an independently
    /// supplied A2 transaction-metadata digest. Frozen raw sources and
    /// unavailable/ambiguous selectors cannot serve as OTA targets.
    /// No kernel/mailbox writes, root advances or rollback promises.
    pub fn ota_anchor<P:EncryptedPool,A:RootAuthority>(&mut self,pool:&mut P,
        authority:&mut A,key:&DataKey,transaction:[u8;32],expected_root:RootPin)
        ->Result<OtaAnchor,Error>{
        if transaction==[0;32]{return Err(Error::InvalidContext);}
        let (before,selected)=self.selected()?;
        if selected.allocation.is_none() || authority.current()?!=expected_root{
            return Err(Error::Authentication);
        }
        let geometry=validate_floor(self.config.request,self.config.floor)?;
        {
            let (mut dev,mut root)=self.attach_pooled(pool,authority)?;
            let mut storage=Storage::attach_current(&mut dev,&mut root)?;
            if storage.geometry()!=geometry || storage.active.profile!=Profile::Catalog ||
                root.current()?!=expected_root{return Err(Error::Authentication);}
            storage.verify_current(key,geometry.slots())?;
        }
        if self.selected()?.0!=before || authority.current()?!=expected_root{
            return Err(Error::Authentication);
        }
        let anchor=OtaAnchor{transaction,location:digest(&before.payload),root:expected_root};
        anchor.commitment()?;Ok(anchor)
    }
    /// Recompute from both independent authorities, not a local record
    /// or cached receipt. expected_commitment must come from a trusted
    /// signed/authorized transaction record. Use only at the exact
    /// phase whose root was pinned; a later root needs a new binding.
    pub fn verify_ota_anchor<P:EncryptedPool,A:RootAuthority>(&mut self,pool:&mut P,
        authority:&mut A,key:&DataKey,expected:OtaAnchor,expected_commitment:[u8;32])
        ->Result<(),Error>{
        if expected.commitment()?!=expected_commitment ||
            self.ota_anchor(pool,authority,key,expected.transaction,expected.root)?!=expected{
            return Err(Error::Authentication);
        }Ok(())
    }
    /// Only a committed pooled selection permits the migrated attach.
    /// Later root revisions may advance normally; never accept an older
    /// root or a different root at the relocation generation.
    pub fn attach_pooled<'p,'r,P:EncryptedPool,A:RootAuthority>(&mut self,pool:&'p mut P,
        authority:&'r mut A)->Result<(P::Device<'p>,PooledAuthority<'r,A>),Error>{
        let (_,selection)=self.selected()?;
        let a=selection.allocation.ok_or(Error::Authentication)?;
        let pin=authority.current()?;
        self.config.check_root(pin)?;
        if pin.generation<selection.root.generation ||
            (pin.generation==selection.root.generation && pin!=selection.root) ||
            pool.encrypted_allocation(a.owner).map_err(|_|Error::Authentication)?!=a{
            return Err(Error::Authentication);
        }
        self.config.check_allocation(a)?;
        super::attach_allocation(pool,authority,self.config.request,a,pin)
    }
}
