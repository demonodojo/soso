//! Explicit offline migration of an existing encrypted catalog from
//! a reserved raw range to the common pool. The independent location
//! NV selects the only writable incarnation. The caller must enforce
//! check_raw/attach_pooled at ALL mount paths, hold physical/index
//! leases and independently authenticate the raw source range. Never
//! mount both; never reclaim the source merely because a copy exists.
//! Not wired into installed boot or the legacy raw mount dispatcher.
use super::*;
use crate::nv_checkpoint::{self,Checkpoint,Domain,NvDigest,Slots};
const MAGIC:&[u8;8]=b"SOSOVL01";
const BYTES:usize=200;

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct Config{
    pub source:[u8;32], // independently verified physical identity and range
    pub pool:[u8;32],
    pub request:GenesisRequest,
    pub guarantee:u64,
    pub floor:u64,
}
impl Config{
    pub fn binding(self)->Result<[u8;32],Error>{
        validate_floor(self.request,self.floor)?;
        let r=self.request;
        if self.source==[0;32] || self.pool==[0;32] || self.source==self.pool ||
            r.device==[0;16] || r.binding==[0;32] || r.key_epoch==0 ||
            self.guarantee<self.floor || self.guarantee>r.physical_blocks{
            return Err(Error::InvalidContext);
        }
        use sha2::{Digest,Sha256};
        let mut h=Sha256::new();h.update(b"soso encrypted relocation v1\0");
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
        let mut h=Sha256::new();h.update(b"soso relocating catalog owner v1\0");
        h.update(self.binding()?);Ok(h.finalize().into())
    }
    fn check_allocation(self,a:EncryptedAllocation)->Result<(),Error>{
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
        let mut p=alloc::vec![0;BYTES];p[..8].copy_from_slice(MAGIC);
        p[8..40].copy_from_slice(&config.binding()?);
        let revision=if self.allocation.is_some(){2u64}else{1u64};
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
        if p.len()!=BYTES || &p[..8]!=MAGIC{return Err(Error::Authentication);}
        let field=|at:usize|u64::from_le_bytes(p[at..at+8].try_into().unwrap());
        let r=config.request;
        let root=RootPin{device:r.device,binding:r.binding,key_epoch:r.key_epoch,
            generation:field(48),digest:p[56..88].try_into().unwrap()};
        let allocation=match c.revision{
            1=>None,
            2=>Some(EncryptedAllocation{pool:p[88..120].try_into().unwrap(),owner:p[120..152].try_into().unwrap(),
                birth:field(152),volume:field(160),blocks:field(168),floor:field(176),guarantee:field(184)}),
            _=>return Err(Error::Authentication),
        };
        let s=Self{root,allocation};
        if s.checkpoint(config)?!=*c{return Err(Error::Authentication);}
        Ok(s)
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
        if source!=self.config.source || s.allocation.is_some() || s.root!=pin{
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
            if source_binding!=config.source || selection.allocation.is_some() ||
                selection.root!=pin || pool.pin().map_err(|_|Error::Authentication)?.binding!=config.pool ||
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
