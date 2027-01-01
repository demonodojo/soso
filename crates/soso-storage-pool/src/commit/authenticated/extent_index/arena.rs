//! Explicit auxiliary index profile on a dedicated physical region.
//! It authenticates an index for an EXACT independently selected dynamic
//! map. It is not a replacement MapPin or a cross-journal atomic commit.
//! An obsolete or corrupt index never authorizes allocator access.
//! No historical index readers are admitted while the exclusive lease
//! is held; only the selected index root is retained across publications.
use super::*;
use super::super::dynamic::{LocationPin,PIN_SIZE as SOURCE_BYTES};
use alloc::collections::BTreeSet;
use block_dev::BlockDevice;

const MAGIC:&[u8;8]=b"SOSPXA01";
pub const PIN_BYTES:usize=48+SOURCE_BYTES+REF_BYTES;
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct Geometry{pub device_blocks:u64,pub start:u64,pub blocks:u64}
impl Geometry{
    pub fn check(self,source:LocationPin)->Result<(),CommitError>{
        source.encode()?;
        let end=self.start.checked_add(self.blocks).ok_or(CommitError::Geometry)?;
        let pool_end=source.start.checked_add(source.blocks).ok_or(CommitError::Geometry)?;
        if self.blocks==0 || end>self.device_blocks || pool_end>self.device_blocks ||
            (self.start<pool_end && source.start<end){return Err(CommitError::Geometry);}
        Ok(())
    }
}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct IndexPin{
    pub revision:u64,pub geometry:Geometry,pub source:LocationPin,pub root:Option<PageRef>,
}
impl IndexPin{
    pub fn encode(self)->Result<[u8;PIN_BYTES],CommitError>{
        self.geometry.check(self.source)?;
        if self.revision==0 || self.root.is_some_and(|r|r.address>=self.geometry.blocks ||
            u64::from(r.level)>=self.geometry.blocks){return Err(CommitError::Geometry);}
        let mut bytes=[0;PIN_BYTES];bytes[..8].copy_from_slice(MAGIC);
        for (i,n) in [self.revision,self.geometry.device_blocks,self.geometry.start,self.geometry.blocks].into_iter().enumerate(){
            put64(&mut bytes,8+i*8,n);
        }
        bytes[48..48+SOURCE_BYTES].copy_from_slice(&self.source.encode()?);
        if let Some(root)=self.root{
            bytes[40]=1;bytes[48+SOURCE_BYTES..].copy_from_slice(&root.encode()?);
        }
        Ok(bytes)
    }
    pub fn decode(bytes:&[u8])->Result<Self,CommitError>{
        if bytes.len()!=PIN_BYTES || &bytes[..8]!=MAGIC{return Err(CommitError::Corrupt);}
        let n=|at:usize|read_u64(&bytes[at..at+8]);
        let source=LocationPin::decode(&bytes[48..48+SOURCE_BYTES])?;
        let root=match bytes[40]{
            0=>None,1=>Some(PageRef::decode(&bytes[48+SOURCE_BYTES..])?),
            _=>return Err(CommitError::Corrupt)
        };
        let pin=Self{revision:n(8),geometry:Geometry{device_blocks:n(16),start:n(24),blocks:n(32)},source,root};
        if pin.encode()?.as_slice()!=bytes{return Err(CommitError::Corrupt);}Ok(pin)
    }
    pub fn successor(self,next:Self)->Result<(),CommitError>{
        self.encode()?;next.encode()?;
        if self.revision.checked_add(1)!=Some(next.revision) || self.geometry!=next.geometry ||
            self.source.device!=next.source.device || self.source.start!=next.source.start ||
            self.source.blocks!=next.source.blocks || self.source.map.binding!=next.source.map.binding ||
            next.source.map.generation<self.source.map.generation ||
            (next.source.map.generation==self.source.map.generation && next.source!=self.source){
            return Err(CommitError::Conflict);
        }
        Ok(())
    }
}

/// Separate monotonic selector. A failed operation may have committed.
/// Never retry against the old in-memory pin. The real adapter must
/// authenticate its own independent NV definition and use SHA-256.
pub trait IndexAuthority{
    fn binding(&self)->[u8;32];
    fn current(&mut self)->Result<IndexPin,CommitError>;
    fn check_unused(&mut self,initial:[u8;32])->Result<(),CommitError>;
    fn initialize(&mut self,initial:[u8;32],pin:IndexPin)->Result<(),CommitError>;
    fn compare_exchange(&mut self,old:IndexPin,next:IndexPin)->Result<(),CommitError>;
    fn sha256(&self,page:&Block)->[u8;32];
    fn fence(&mut self);
}

// Every selected page is reserved before any new allocation. New pages
// remain excluded until the entire session is closed. No reclamation
// on a failed CAS, and no parsing unselected/abandoned pages for free space.
struct Arena<'a,D,A>{dev:&'a mut D,authority:&'a A,occupied:BTreeSet<u64>,reserved:Vec<u64>,staged:Option<Vec<(u64,Block)>>}
impl<D:BlockDevice,A:IndexAuthority> PageStore for Arena<'_,D,A>{
    fn block_count(&self)->u64{self.dev.block_count()}
    fn read_fresh(&mut self,address:u64,out:&mut Block)->Result<(),CommitError>{
        out.fill(0);
        if address>=self.block_count(){return Err(CommitError::Geometry);}
        if let Some(staged)=&self.staged{
            if let Ok(i)=staged.binary_search_by_key(&address,|p|p.0){
                *out=staged[i].1;return Ok(());
            }
        }
        self.dev.invalidate_block(address);
        if self.dev.read_block(address,out).is_err() || self.dev.last_read_cached(){
            out.fill(0);return Err(CommitError::Io);
        }
        Ok(())
    }
    fn reserve_new(&mut self,pages:u64)->Result<(),CommitError>{
        if !self.reserved.is_empty(){return Err(CommitError::Conflict);}
        let occupied=u64::try_from(self.occupied.len()).map_err(|_|CommitError::Geometry)?;
        if pages>self.block_count().checked_sub(occupied).ok_or(CommitError::Corrupt)?{
            return Err(CommitError::Allocation(crate::Error::NoSpace));
        }
        let count=usize::try_from(pages).map_err(|_|ImageError::TooLarge)?;
        if let Some(staged)=&mut self.staged{
            staged.try_reserve(count).map_err(|_|ImageError::TooLarge)?;
        }
        let mut selected=Vec::new();
        selected.try_reserve_exact(count).map_err(|_|ImageError::TooLarge)?;
        let mut at=0u64;
        for &used in &self.occupied{
            if used>=self.block_count(){return Err(CommitError::Corrupt);}
            while at<used && selected.len()<count{selected.push(at);at+=1;}
            if selected.len()==count{break;}
            at=used+1;
        }
        while selected.len()<count && at<self.block_count(){selected.push(at);at+=1;}
        if selected.len()!=count{return Err(CommitError::Corrupt);}
        for &p in &selected{
            if !self.occupied.insert(p){return Err(CommitError::Corrupt);}
        }
        selected.reverse();self.reserved=selected;Ok(())
    }
    fn stage_new(&mut self,page:&Block)->Result<u64,CommitError>{
        let at=self.reserved.pop().ok_or(CommitError::Conflict)?;
        if let Some(staged)=&mut self.staged{
            // A later edit may reuse an abandoned RAM-only page. Keep
            // the overlay ordered even when those addresses are recycled.
            let i=match staged.binary_search_by_key(&at,|p|p.0){
                Ok(_)=>return Err(CommitError::Corrupt),Err(i)=>i,
            };
            staged.insert(i,(at,*page));
        }else{
            self.dev.write_block(at,page).map_err(|_|CommitError::Io)?;
            self.dev.invalidate_block(at);
        }
        Ok(at)
    }
    fn sha256(&self,page:&Block)->[u8;32]{self.authority.sha256(page)}
}

impl<D:BlockDevice,A:IndexAuthority> Arena<'_,D,A>{
    // Planning pages are never on disk and cannot be reachable from the
    // selected old root. Only physical ENOSPC permits dense replanning.
    fn discard_plan(&mut self){
        if let Some(staged)=self.staged.take(){
            for (at,_) in staged{self.occupied.remove(&at);}
        }
        for at in self.reserved.drain(..){self.occupied.remove(&at);}
    }

    fn needed_pages(&self,root:Option<PageRef>)->Result<Vec<bool>,CommitError>{
        if !self.reserved.is_empty(){return Err(CommitError::Corrupt);}
        let staged=self.staged.as_ref().ok_or(CommitError::Conflict)?;
        let mut needed=Vec::new();
        needed.try_reserve_exact(staged.len()).map_err(|_|ImageError::TooLarge)?;
        needed.resize(staged.len(),false);
        let mut todo=Vec::new();
        if let Some(root)=root{todo.try_reserve(1).map_err(|_|ImageError::TooLarge)?;todo.push(root);}
        while let Some(r)=todo.pop(){
            // An unchanged immutable page cannot reference a newly staged
            // page. No need to traverse its descendants in this pass.
            let Ok(i)=staged.binary_search_by_key(&r.address,|p|p.0) else{continue;};
            if needed[i] || self.authority.sha256(&staged[i].1)!=r.digest{
                return Err(CommitError::Corrupt);
            }
            needed[i]=true;
            if let Node::Branch{children,..}=Node::decode(&staged[i].1)?{
                todo.try_reserve(children.len()).map_err(|_|ImageError::TooLarge)?;
                todo.extend(children);
            }
        }
        Ok(needed)
    }

    fn prune_plan(&mut self,root:Option<PageRef>)->Result<(),CommitError>{
        let needed=self.needed_pages(root)?;
        let staged=self.staged.as_mut().ok_or(CommitError::Conflict)?;
        // Only RAM-only intermediate pages may return to the planner.
        // The entire old authenticated root remains occupied regardless
        // of its reachability from the candidate. No device I/O occurred.
        let occupied=&mut self.occupied;
        let mut i=0;
        staged.retain(|(at,_)|{
            let keep=needed[i];i+=1;
            if !keep{occupied.remove(at);}
            keep
        });
        Ok(())
    }

    fn write_plan(&mut self,root:Option<PageRef>)->Result<(),CommitError>{
        let needed=self.needed_pages(root)?;
        let staged=self.staged.take().ok_or(CommitError::Conflict)?;
        // All reservations and the complete plan precede the first write.
        // Intermediate path copies not reachable from the final root do
        // not reach the device. Never overwrite an old selected page.
        for ((at,page),needed) in staged.into_iter().zip(needed){
            if needed{
                self.dev.write_block(at,&page).map_err(|_|CommitError::Io)?;
                self.dev.invalidate_block(at);
            }
        }
        Ok(())
    }
}

fn same_source_geometry(a:LocationPin,b:LocationPin)->bool{
    a.device==b.device && a.start==b.start && a.blocks==b.blocks && a.map.binding==b.map.binding
}

// Authenticate every selected page before marking it occupied. Merge
// the ordered entries against the independently verified map, retaining
// only changed keys, not a second copy of all extents.
fn inspect<D:BlockDevice,A:IndexAuthority>(arena:&mut Arena<'_,D,A>,root:Option<PageRef>,map:&Allocator)
    ->Result<Vec<(Key,Option<Entry>)>,CommitError>{
    let mut pending=Vec::new();
    if let Some(root)=root{pending.try_reserve(1).map_err(|_|ImageError::TooLarge)?;pending.push(root);}
    let mut expected=allocator_entries(map).peekable();
    let mut changes=Vec::new();
    let mut note=|key,value|->Result<(),CommitError>{
        changes.try_reserve(1).map_err(|_|ImageError::TooLarge)?;
        changes.push((key,value));Ok(())
    };
    let mut count=0u64;let mut prior=None;
    while let Some(r)=pending.pop(){
        if !arena.occupied.insert(r.address){return Err(CommitError::Corrupt);}
        match load(arena,r)?{
            Node::Branch{children,..}=>{
                pending.try_reserve(children.len()).map_err(|_|ImageError::TooLarge)?;
                pending.extend(children.into_iter().rev());
            },
            Node::Leaf(entries)=>for e in entries{
                if prior.is_some_and(|p|e.key<=p){return Err(CommitError::Corrupt);}
                prior=Some(e.key);count=count.checked_add(1).ok_or(CommitError::Corrupt)?;
                while expected.peek().is_some_and(|p|p.key<e.key){
                    let p=expected.next().unwrap();note(p.key,Some(p))?;
                }
                if expected.peek().is_some_and(|p|p.key==e.key){
                    let p=expected.next().unwrap();if p!=e{note(p.key,Some(p))?;}
                }else{note(e.key,None)?;}
            }
        }
    }
    if count!=root.map_or(0,|r|r.count){return Err(CommitError::Corrupt);}
    for p in expected{note(p.key,Some(p))?;}
    drop(note);
    Ok(changes)
}

fn checked_pin(pin:IndexPin,geometry:Geometry,source:LocationPin)->Result<(),CommitError>{
    pin.encode()?;
    if pin.geometry!=geometry || !same_source_geometry(pin.source,source) ||
        pin.source.map.generation>source.map.generation ||
        (pin.source.map.generation==source.map.generation && pin.source!=source){
        return Err(CommitError::Conflict);
    }
    Ok(())
}

// Internal only: the Dynamic leased entrypoint supplies the already
// authenticated allocator and exact source pin under the common lease.
pub(in crate::commit::authenticated) fn refresh<D:BlockDevice,A:IndexAuthority>(
    dev:&mut D,authority:&mut A,geometry:Geometry,source:LocationPin,map:&Allocator,
    initial:Option<[u8;32]>)->Result<IndexPin,CommitError>{
    let result=(||{
        geometry.check(source)?;
        if dev.block_count()!=geometry.blocks || map.start!=source.start || map.total!=source.blocks{
            return Err(CommitError::Geometry);
        }
        let old=if let Some(initial)=initial{
            authority.check_unused(initial)?;
            None
        }else{
            let pin=authority.current()?;checked_pin(pin,geometry,source)?;Some(pin)
        };
        let revision=match old{Some(pin)=>pin.revision.checked_add(1).ok_or(CommitError::GenerationOverflow)?,None=>1};
        let root={
            let mut arena=Arena{dev,authority:&*authority,occupied:BTreeSet::new(),reserved:Vec::new(),staged:None};
            if old.is_none(){
                // Explicit provisioning only. An unused NV digest alone
                // is not permission to overwrite an existing arena.
                let mut page=[0;BLOCK_SIZE];
                for at in 0..geometry.blocks{
                    arena.read_fresh(at,&mut page)?;
                    if page.iter().any(|&b|b!=0){return Err(CommitError::NotBlank);}
                }
            }
            let previous=old.and_then(|p|p.root);
            let root=if old.is_none(){
                build_from_allocator(&mut arena,map)?
            }else{
                let changes=inspect(&mut arena,previous,map)?;
                if old.is_some_and(|p|p.source==source) && !changes.is_empty(){
                    // A selected index for this exact map must agree with
                    // it. Do not turn inconsistency into an implicit repair.
                    return Err(CommitError::Corrupt);
                }
                match changes.as_slice(){
                    []=>previous,
                    &[(key,value)]=>edit(&mut arena,previous,key,value)?.0,
                    _=>{
                        arena.staged=Some(Vec::new());
                        let planned=(||{
                            let mut root=previous;
                            for (key,value) in changes{
                                root=edit(&mut arena,root,key,value)?.0;
                                arena.prune_plan(root)?;
                            }
                            verify_against_allocator(&mut arena,root,map)?;
                            Ok::<_,CommitError>(root)
                        })();
                        match planned{
                            Ok(root)=>{arena.write_plan(root)?;root},
                            Err(CommitError::Allocation(crate::Error::NoSpace))=>{
                                // Dense compaction can require fewer free
                                // pages than sequential path copies. No I/O
                                // has occurred, and only old pages remain
                                // occupied after discarding the plan.
                                arena.discard_plan();
                                build_from_allocator(&mut arena,map)?
                            },
                            Err(error)=>return Err(error),
                        }
                    }
                }
            };
            if !arena.reserved.is_empty(){return Err(CommitError::Corrupt);}
            arena.dev.flush().map_err(|_|CommitError::Io)?;
            verify_against_allocator(&mut arena,root,map)?;
            root
        };
        let next=IndexPin{revision,geometry,source,root};
        next.encode()?;
        if let Some(old)=old{
            // Same exact source may be audited without another NV extend.
            if old.source==source && old.root==root{
                if authority.current()?!=old{return Err(CommitError::Conflict);}
                return Ok(old);
            }
            old.successor(next)?;
            if authority.current()?!=old{return Err(CommitError::Conflict);}
            authority.compare_exchange(old,next)?;
        }else{
            authority.initialize(initial.ok_or(CommitError::Conflict)?,next)?;
        }
        if authority.current()?!=next{return Err(CommitError::Conflict);}
        Ok(next)
    })();
    if result.is_err(){authority.fence();}
    result
}

pub(in crate::commit::authenticated) fn verify_selected<D:BlockDevice,A:IndexAuthority>(
    dev:&mut D,authority:&mut A,geometry:Geometry,source:LocationPin,map:&Allocator)
    ->Result<IndexPin,CommitError>{
    let result=(||{
        geometry.check(source)?;
        if dev.block_count()!=geometry.blocks || map.start!=source.start || map.total!=source.blocks{
            return Err(CommitError::Geometry);
        }
        let pin=authority.current()?;
        checked_pin(pin,geometry,source)?;
        if pin.source!=source{return Err(CommitError::Conflict);}
        let mut arena=Arena{dev,authority:&*authority,occupied:BTreeSet::new(),reserved:Vec::new(),staged:None};
        verify_against_allocator(&mut arena,pin.root,map)?;
        drop(arena);
        if authority.current()?!=pin{return Err(CommitError::Conflict);}
        Ok(pin)
    })();
    if result.is_err(){authority.fence();}
    result
}


#[cfg(test)]
mod tests{
    use super::*;
    use block_dev::MemBlockDevice;
    struct Authority{pin:Option<IndexPin>,fenced:bool}
    impl IndexAuthority for Authority{
        fn binding(&self)->[u8;32]{[3;32]}
        fn current(&mut self)->Result<IndexPin,CommitError>{
            if self.fenced{return Err(CommitError::Poisoned);}
            self.pin.ok_or(CommitError::Conflict)
        }
        fn check_unused(&mut self,initial:[u8;32])->Result<(),CommitError>{
            if self.fenced || self.pin.is_some() || initial!=[1;32]{return Err(CommitError::Conflict);}
            Ok(())
        }
        fn initialize(&mut self,initial:[u8;32],pin:IndexPin)->Result<(),CommitError>{
            self.check_unused(initial)?;
            if pin.revision!=1{return Err(CommitError::Conflict);}
            self.pin=Some(pin);Ok(())
        }
        fn compare_exchange(&mut self,old:IndexPin,next:IndexPin)->Result<(),CommitError>{
            if self.current()?!=old{return Err(CommitError::Conflict);}
            old.successor(next)?;self.pin=Some(next);Ok(())
        }
        fn sha256(&self,page:&Block)->[u8;32]{
            // Test oracle, not cryptographic authority.
            let mut out=[1u8;32];
            for (i,&byte) in page.iter().enumerate(){out[i%32]=out[i%32].wrapping_mul(31).wrapping_add(byte);}
            out[0]|=1;out
        }
        fn fence(&mut self){self.fenced=true;}
    }
    fn source(generation:u64)->LocationPin{
        LocationPin{device:[4;32],start:0,blocks:64,bank_start:generation%64,
            bank_blocks:1,bank_volume:2,len:100,
            map:super::super::super::MapPin{binding:[5;32],generation,
                slot:((generation-1)&1) as u8,digest:[generation as u8;32]},head_digest:[6;32]}
    }
    #[test]
    fn auxiliary_index_multi_edit_keeps_unchanged_subtrees(){
        let mut map=Allocator::new(0,2048).unwrap();
        map.create_volume(1,2048).unwrap();
        for n in 0..1000u64{map.allocate(1,n*2,1,1).unwrap();}
        let geometry=Geometry{device_blocks:2080,start:2048,blocks:32};
        let mut disk=MemBlockDevice::new(32);
        let mut authority=Authority{pin:None,fenced:false};
        let first_source=LocationPin{blocks:2048,..source(1)};
        let first=refresh(&mut disk,&mut authority,geometry,first_source,&map,Some([1;32])).unwrap();
        let old_children={
            let mut arena=Arena{dev:&mut disk,authority:&authority,occupied:BTreeSet::new(),reserved:Vec::new(),staged:None};
            let Node::Branch{children,..}=load(&mut arena,first.root.unwrap()).unwrap() else{panic!("branch");};
            children
        };
        let before=disk.data().to_vec();
        for n in 1000..1002u64{map.allocate(1,n*2,1,1).unwrap();}
        let second_source=LocationPin{blocks:2048,..source(2)};
        let second=refresh(&mut disk,&mut authority,geometry,second_source,&map,None).unwrap();
        assert_eq!(second.root.unwrap().count,1002);
        // Both inserts hit the last leaf; only the final leaf and root
        // should be physically written, not intermediate copies.
        let changed=before.chunks_exact(BLOCK_SIZE).zip(disk.data().chunks_exact(BLOCK_SIZE))
            .filter(|(a,b)|a!=b).count();
        assert_eq!(changed,2);
        let mut arena=Arena{dev:&mut disk,authority:&authority,occupied:BTreeSet::new(),reserved:Vec::new(),staged:None};
        let Node::Branch{children,..}=load(&mut arena,second.root.unwrap()).unwrap() else{panic!("branch");};
        assert_eq!(&children[..children.len()-1],&old_children[..old_children.len()-1]);
        assert_eq!(verify(&mut arena,first.root,|_|Ok(())).unwrap(),1000);
        verify_against_allocator(&mut arena,second.root,&map).unwrap();
    }
    #[test]
    fn auxiliary_index_multi_edit_recycles_only_ram_pages(){
        let mut map=Allocator::new(0,512).unwrap();
        map.create_volume(1,512).unwrap();
        for n in 0..130u64{map.allocate(1,n*2,1,1).unwrap();}
        // Three selected pages and four pages of CoW workspace suffice
        // for many edits of the same leaf, without a dense rebuild.
        let geometry=Geometry{device_blocks:519,start:512,blocks:7};
        let mut disk=MemBlockDevice::new(7);
        let mut authority=Authority{pin:None,fenced:false};
        let first=refresh(&mut disk,&mut authority,geometry,LocationPin{blocks:512,..source(1)},&map,Some([1;32])).unwrap();
        let before=disk.data().to_vec();
        for n in 130..160u64{map.allocate(1,n*2,1,1).unwrap();}
        let next=refresh(&mut disk,&mut authority,geometry,LocationPin{blocks:512,..source(2)},&map,None).unwrap();
        let changed=before.chunks_exact(BLOCK_SIZE).zip(disk.data().chunks_exact(BLOCK_SIZE))
            .filter(|(a,b)|a!=b).count();
        assert_eq!(changed,2);
        let mut arena=Arena{dev:&mut disk,authority:&authority,occupied:BTreeSet::new(),reserved:Vec::new(),staged:None};
        let Node::Branch{children:old,..}=load(&mut arena,first.root.unwrap()).unwrap() else{panic!("old branch");};
        let Node::Branch{children:new,..}=load(&mut arena,next.root.unwrap()).unwrap() else{panic!("new branch");};
        assert_eq!(old[0],new[0]);
        assert_eq!(verify(&mut arena,first.root,|_|Ok(())).unwrap(),130);
        verify_against_allocator(&mut arena,next.root,&map).unwrap();
    }
    #[test]
    fn auxiliary_index_multi_edit_enospc_has_no_physical_prefix(){
        for blocks in [5,6]{
            let mut map=Allocator::new(0,512).unwrap();
            map.create_volume(1,512).unwrap();
            for n in 0..130u64{map.allocate(1,n*2,1,1).unwrap();}
            let geometry=Geometry{device_blocks:512+blocks,start:512,blocks};
            let mut disk=MemBlockDevice::new(blocks);
            let mut authority=Authority{pin:None,fenced:false};
            let first=refresh(&mut disk,&mut authority,geometry,LocationPin{blocks:512,..source(1)},&map,Some([1;32])).unwrap();
            let before=disk.data().to_vec();
            for n in 130..132u64{map.allocate(1,n*2,1,1).unwrap();}
            let next=refresh(&mut disk,&mut authority,geometry,LocationPin{blocks:512,..source(2)},&map,None);
            if blocks==5{
                assert_eq!(next,Err(CommitError::Allocation(crate::Error::NoSpace)));
                assert_eq!(disk.data(),before.as_slice());
                assert_eq!(authority.pin,Some(first));
            }else{
                // Three free pages fit a dense rebuild but not both
                // sequential copies. Fallback happens before any I/O.
                let next=next.unwrap();
                assert_eq!(next.root.unwrap().count,132);
                verify_selected(&mut disk,&mut authority,geometry,LocationPin{blocks:512,..source(2)},&map).unwrap();
            }
        }
    }

    #[test]
    fn auxiliary_index_enospc_never_reuses_current_page(){
        let mut map=Allocator::new(0,64).unwrap();
        map.create_volume(1,64).unwrap();map.allocate(1,0,1,1).unwrap();
        let geometry=Geometry{device_blocks:65,start:64,blocks:1};
        let mut disk=MemBlockDevice::new(1);
        let mut authority=Authority{pin:None,fenced:false};
        let selected=refresh(&mut disk,&mut authority,geometry,source(1),&map,Some([1;32])).unwrap();
        let bytes=disk.data().to_vec();
        map.allocate(1,2,1,1).unwrap();
        assert_eq!(refresh(&mut disk,&mut authority,geometry,source(2),&map,None),
            Err(CommitError::Allocation(crate::Error::NoSpace)));
        assert_eq!(disk.data(),bytes.as_slice());assert_eq!(authority.pin,Some(selected));
        authority.fenced=false;
        assert!(verify_selected(&mut disk,&mut authority,geometry,source(2),&map).is_err());
        assert_eq!(disk.data(),bytes.as_slice());
    }
    #[test]
    fn auxiliary_index_provisioning_refuses_nonblank_and_overlapping_region(){
        let mut map=Allocator::new(0,64).unwrap();map.create_volume(1,64).unwrap();
        let geometry=Geometry{device_blocks:65,start:64,blocks:1};
        let mut disk=MemBlockDevice::new(1);disk.data_mut()[7]=9;
        let before=disk.data().to_vec();
        let mut authority=Authority{pin:None,fenced:false};
        assert_eq!(refresh(&mut disk,&mut authority,geometry,source(1),&map,Some([1;32])),Err(CommitError::NotBlank));
        assert_eq!(disk.data(),before.as_slice());assert_eq!(authority.pin,None);
        assert!(Geometry{device_blocks:65,start:63,blocks:1}.check(source(1)).is_err());
    }
}
