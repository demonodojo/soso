//! Experimental immutable, authenticated extent index. Each edit
//! copies only the search path and split pages. No MapPin format change:
//! the root of this index is not yet a substitute for the canonical
//! allocator or its independently authenticated ownership/guarantees.
//! The caller owns an exclusive COW allocator, reserves pages before
//! staging, and flushes and verifies before publishing an external pin.
//! Stage must NEVER allocate an address reachable from the selected root.
use super::*;
pub mod arena;
use block_dev::{Block,BLOCK_SIZE};

const MAGIC:&[u8;8]=b"SOSPXT01";
const HEADER:usize=16;
const LEAF_BYTES:usize=32;
pub const REF_BYTES:usize=88;
const LEAF_MAX:usize=(BLOCK_SIZE-HEADER)/LEAF_BYTES;
const BRANCH_MAX:usize=(BLOCK_SIZE-HEADER)/REF_BYTES;

#[derive(Clone,Copy,Debug,PartialEq,Eq,PartialOrd,Ord)]
pub struct Key{pub volume:u64,pub logical:u64}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct Entry{pub key:Key,pub physical:u64,pub blocks:u64}
impl Entry{
    fn check(self)->Result<(),CommitError>{
        if self.key.volume==0 || self.blocks==0 ||
            self.key.logical.checked_add(self.blocks).is_none() ||
            self.physical.checked_add(self.blocks).is_none(){return Err(CommitError::Corrupt);}
        Ok(())
    }
}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct PageRef{
    pub address:u64,pub digest:[u8;32],pub count:u64,pub level:u32,
    pub first:Key,pub last:Key,
}
fn put64(out:&mut [u8],at:usize,n:u64){out[at..at+8].copy_from_slice(&n.to_le_bytes());}
fn put_key(out:&mut [u8],at:usize,key:Key){put64(out,at,key.volume);put64(out,at+8,key.logical);}
fn key(bytes:&[u8],at:usize)->Key{Key{volume:read_u64(&bytes[at..at+8]),logical:read_u64(&bytes[at+8..at+16])}}
impl PageRef{
    pub fn encode(self)->Result<[u8;REF_BYTES],CommitError>{
        if self.digest==[0;32] || self.count==0 || self.first.volume==0 ||
            self.first>self.last || (self.count==1 && self.first!=self.last) ||
            (self.count>1 && self.first==self.last){return Err(CommitError::Corrupt);}
        let mut out=[0;REF_BYTES];
        put64(&mut out,0,self.address);out[8..40].copy_from_slice(&self.digest);
        put64(&mut out,40,self.count);out[48..52].copy_from_slice(&self.level.to_le_bytes());
        put_key(&mut out,56,self.first);put_key(&mut out,72,self.last);Ok(out)
    }
    pub fn decode(bytes:&[u8])->Result<Self,CommitError>{
        if bytes.len()!=REF_BYTES{return Err(CommitError::Corrupt);}
        let r=Self{address:read_u64(&bytes[..8]),digest:bytes[8..40].try_into().unwrap(),
            count:read_u64(&bytes[40..48]),level:u32::from_le_bytes(bytes[48..52].try_into().unwrap()),
            first:key(bytes,56),last:key(bytes,72)};
        if r.encode()?.as_slice()!=bytes{return Err(CommitError::Corrupt);}Ok(r)
    }
}

/// A staging interface, not a publication authority. All addresses are
/// relative to a pinned physical geometry. read_fresh must bypass cache;
/// stage_new allocates a fresh page and never overwrites retained pages.
/// On failure the entire staged suffix must be abandoned or recovered
/// by the outer allocator. The index never frees or reuses addresses.
pub trait PageStore{
    fn block_count(&self)->u64;
    fn read_fresh(&mut self,address:u64,out:&mut Block)->Result<(),CommitError>;
    /// Reserve exactly the pages for one edit before the first stage.
    /// No selected page may be counted as free, including pages that
    /// would become unreachable after the edit. The caller owns cleanup
    /// if subsequent I/O or publication fails.
    fn reserve_new(&mut self,pages:u64)->Result<(),CommitError>;
    fn stage_new(&mut self,page:&Block)->Result<u64,CommitError>;
    fn sha256(&self,page:&Block)->[u8;32];
}

enum Node{Leaf(Vec<Entry>),Branch{level:u32,children:Vec<PageRef>}}
impl Node{
    fn summary(&self)->Result<(u32,u64,Key,Key),CommitError>{
        match self{
            Self::Leaf(entries)=>{
                let first=entries.first().ok_or(CommitError::Corrupt)?.key;
                let last=entries.last().unwrap().key;
                for e in entries{e.check()?;}
                if entries.windows(2).any(|p|p[0].key>=p[1].key){return Err(CommitError::Corrupt);}
                Ok((0,entries.len() as u64,first,last))
            },
            Self::Branch{level,children}=>{
                let first=children.first().ok_or(CommitError::Corrupt)?.first;
                let last=children.last().unwrap().last;
                let mut count=0u64;
                for c in children{
                    c.encode()?;
                    if c.level.checked_add(1)!=Some(*level){return Err(CommitError::Corrupt);}
                    count=count.checked_add(c.count).ok_or(CommitError::Corrupt)?;
                }
                if children.windows(2).any(|p|p[0].last>=p[1].first){return Err(CommitError::Corrupt);}
                Ok((*level,count,first,last))
            }
        }
    }
    fn encode(&self)->Result<Block,CommitError>{
        let (level,_,_,_)=self.summary()?;
        let mut page=[0;BLOCK_SIZE];page[..8].copy_from_slice(MAGIC);
        page[8..12].copy_from_slice(&level.to_le_bytes());
        match self{
            Self::Leaf(entries)=>{
                if entries.len()>LEAF_MAX{return Err(CommitError::Geometry);}
                page[12..16].copy_from_slice(&(entries.len() as u32).to_le_bytes());
                for (i,e) in entries.iter().enumerate(){
                    let at=HEADER+i*LEAF_BYTES;put_key(&mut page,at,e.key);
                    put64(&mut page,at+16,e.physical);put64(&mut page,at+24,e.blocks);
                }
            },
            Self::Branch{children,..}=>{
                if children.len()>BRANCH_MAX{return Err(CommitError::Geometry);}
                page[12..16].copy_from_slice(&(children.len() as u32).to_le_bytes());
                for (i,c) in children.iter().enumerate(){
                    let at=HEADER+i*REF_BYTES;page[at..at+REF_BYTES].copy_from_slice(&c.encode()?);
                }
            }
        }
        Ok(page)
    }
    fn decode(page:&Block)->Result<Self,CommitError>{
        if &page[..8]!=MAGIC{return Err(CommitError::Corrupt);}
        let level=u32::from_le_bytes(page[8..12].try_into().unwrap());
        let n=u32::from_le_bytes(page[12..16].try_into().unwrap()) as usize;
        if n==0 || n>if level==0{LEAF_MAX}else{BRANCH_MAX}{return Err(CommitError::Corrupt);}
        let node=if level==0{
            let mut entries=Vec::new();entries.try_reserve_exact(n).map_err(|_|ImageError::TooLarge)?;
            for i in 0..n{
                let at=HEADER+i*LEAF_BYTES;
                entries.push(Entry{key:key(page,at),physical:read_u64(&page[at+16..at+24]),blocks:read_u64(&page[at+24..at+32])});
            }
            Self::Leaf(entries)
        }else{
            let mut children=Vec::new();children.try_reserve_exact(n).map_err(|_|ImageError::TooLarge)?;
            for i in 0..n{let at=HEADER+i*REF_BYTES;children.push(PageRef::decode(&page[at..at+REF_BYTES])?);}
            Self::Branch{level,children}
        };
        if node.encode()?!=*page{return Err(CommitError::Corrupt);}Ok(node)
    }
}
fn load(store:&mut impl PageStore,r:PageRef)->Result<Node,CommitError>{
    r.encode()?;
    if r.address>=store.block_count() || u64::from(r.level)>=store.block_count(){return Err(CommitError::Corrupt);}
    let mut page=[0;BLOCK_SIZE];store.read_fresh(r.address,&mut page)?;
    if store.sha256(&page)!=r.digest{return Err(CommitError::Corrupt);}
    let node=Node::decode(&page)?;
    if node.summary()?!=(r.level,r.count,r.first,r.last){return Err(CommitError::Corrupt);}
    Ok(node)
}
fn stage(store:&mut impl PageStore,node:Node)->Result<PageRef,CommitError>{
    let (level,count,first,last)=node.summary()?;let page=node.encode()?;
    let digest=store.sha256(&page);
    if digest==[0;32]{return Err(CommitError::Corrupt);}
    let address=store.stage_new(&page)?;
    let r=PageRef{address,digest,count,level,first,last};
    load(store,r)?;Ok(r)
}
fn choose(children:&[PageRef],key:Key)->usize{
    children.partition_point(|c|c.last<key).min(children.len()-1)
}

pub fn lookup(store:&mut impl PageStore,root:Option<PageRef>,key:Key)->Result<Option<Entry>,CommitError>{
    let Some(mut r)=root else{return Ok(None);};
    loop{
        match load(store,r)?{
            Node::Leaf(entries)=>return Ok(entries.binary_search_by_key(&key,|e|e.key).ok().map(|i|entries[i])),
            Node::Branch{children,..}=>{
                // Parent authenticated the bounds even when the key is
                // absent. A full walk is still required on initial open.
                let child=children[choose(&children,key)];
                if key<child.first || key>child.last{return Ok(None);}
                r=child;
            }
        }
    }
}

fn stage_leaf(store:&mut impl PageStore,mut entries:Vec<Entry>)->Result<Vec<PageRef>,CommitError>{
    let mut result=Vec::new();result.try_reserve_exact(2).map_err(|_|ImageError::TooLarge)?;
    if entries.is_empty(){return Ok(result);}
    let second=if entries.len()>LEAF_MAX{
        let at=entries.len()/2;let mut tail=Vec::new();
        tail.try_reserve_exact(entries.len()-at).map_err(|_|ImageError::TooLarge)?;
        tail.extend(entries.drain(at..));Some(tail)
    }else{None};
    result.push(stage(store,Node::Leaf(entries))?);
    if let Some(tail)=second{result.push(stage(store,Node::Leaf(tail))?);}
    Ok(result)
}
fn stage_branch(store:&mut impl PageStore,level:u32,mut children:Vec<PageRef>)->Result<Vec<PageRef>,CommitError>{
    let mut result=Vec::new();result.try_reserve_exact(2).map_err(|_|ImageError::TooLarge)?;
    if children.is_empty(){return Ok(result);}
    let second=if children.len()>BRANCH_MAX{
        let at=children.len()/2;let mut tail=Vec::new();
        tail.try_reserve_exact(children.len()-at).map_err(|_|ImageError::TooLarge)?;
        tail.extend(children.drain(at..));Some(tail)
    }else{None};
    result.push(stage(store,Node::Branch{level,children})?);
    if let Some(tail)=second{result.push(stage(store,Node::Branch{level,children:tail})?);}
    Ok(result)
}

/// Insert/replace/remove one exact logical extent key. No implicit
/// coalescing or range deletion; the allocator validates the resulting
/// global ownership separately. Retained roots remain readable.
/// No recursive descent or fixed depth cap; levels strictly decrease.
pub fn edit(store:&mut impl PageStore,root:Option<PageRef>,key:Key,value:Option<Entry>)
    ->Result<(Option<PageRef>,Option<Entry>),CommitError>{
    if key.volume==0{return Err(CommitError::Corrupt);}
    if let Some(e)=value{e.check()?;if e.key!=key{return Err(CommitError::Corrupt);}}
    let Some(mut r)=root else{
        return match value{
            Some(e)=>{
                let mut entries=Vec::new();entries.try_reserve_exact(1).map_err(|_|ImageError::TooLarge)?;
                entries.push(e);store.reserve_new(1)?;
                Ok((Some(stage(store,Node::Leaf(entries))?),None))
            },
            None=>Ok((None,None)),
        };
    };
    let mut path=Vec::new();
    let mut entries=loop{
        match load(store,r)?{
            Node::Leaf(entries)=>break entries,
            Node::Branch{level,children}=>{
                let i=choose(&children,key);r=children[i];
                path.try_reserve(1).map_err(|_|ImageError::TooLarge)?;
                path.push((level,children,i));
            }
        }
    };
    let old=match entries.binary_search_by_key(&key,|e|e.key){
        Ok(i)=>{
            let old=entries[i];
            if value==Some(old){return Ok((root,Some(old)));}
            if let Some(e)=value{entries[i]=e;}else{entries.remove(i);}
            Some(old)
        },
        Err(i)=>{
            let Some(e)=value else{return Ok((root,None));};
            entries.try_reserve(1).map_err(|_|ImageError::TooLarge)?;entries.insert(i,e);None
        }
    };
    // Count exact path-local writes, including propagated splits and
    // collapsed root, before allocating a single shadow page.
    let mut replacement=entries.len().div_ceil(LEAF_MAX);
    let mut pages=replacement as u64;
    let mut collapsed=false;
    for (depth,(_,children,_)) in path.iter().enumerate().rev(){
        let n=children.len().checked_sub(1).and_then(|n|n.checked_add(replacement))
            .ok_or(CommitError::Geometry)?;
        if depth==0 && n==1{collapsed=true;break;}
        replacement=n.div_ceil(BRANCH_MAX);
        pages=pages.checked_add(replacement as u64).ok_or(CommitError::Geometry)?;
    }
    if !collapsed && replacement==2{pages=pages.checked_add(1).ok_or(CommitError::Geometry)?;}
    if pages!=0{store.reserve_new(pages)?;}
    let mut result=stage_leaf(store,entries)?;
    while let Some((level,mut children,i))=path.pop(){
        children.try_reserve(result.len().saturating_sub(1)).map_err(|_|ImageError::TooLarge)?;
        children.remove(i);
        for (offset,child) in result.into_iter().enumerate(){children.insert(i+offset,child);}
        if path.is_empty() && children.len()==1{return Ok((Some(children[0]),old));}
        result=stage_branch(store,level,children)?;
    }
    match result.len(){
        0=>Ok((None,old)),
        1=>Ok((Some(result[0]),old)),
        2=>{
            let level=result[0].level.checked_add(1).ok_or(CommitError::Geometry)?;
            Ok((Some(stage(store,Node::Branch{level,children:result})?),old))
        },
        _=>Err(CommitError::Corrupt)
    }
}

/// Authenticate every reachable page, reject physical aliases and visit
/// leaf records in exact global key order. Used at bootstrap or explicit
/// audit; no trusting just the parent summary as ownership evidence.
/// The visitor must validate volume policies and physical disjointness
/// against trusted geometry before allowing any allocator publication.
pub fn verify(store:&mut impl PageStore,root:Option<PageRef>,visit:impl FnMut(Entry)->Result<(),CommitError>)
    ->Result<u64,CommitError>{
    Ok(verify_reachable(store,root,visit)?.0)
}

/// Return the exact authenticated physical page set, not just the
/// number of extents. A caller reconstructing a primary allocator must
/// charge these pages as metadata and reject overlaps with payload.
pub(in crate::commit::authenticated) fn verify_reachable(
    store:&mut impl PageStore,root:Option<PageRef>,mut visit:impl FnMut(Entry)->Result<(),CommitError>)
    ->Result<(u64,alloc::collections::BTreeSet<u64>),CommitError>{
    let Some(root)=root else{return Ok((0,alloc::collections::BTreeSet::new()));};
    let mut todo=Vec::new();todo.try_reserve(1).map_err(|_|ImageError::TooLarge)?;todo.push(root);
    let mut seen=alloc::collections::BTreeSet::new();
    let mut count=0u64;let mut last=None;
    while let Some(r)=todo.pop(){
        if !seen.insert(r.address){return Err(CommitError::Corrupt);}
        match load(store,r)?{
            Node::Leaf(entries)=>for e in entries{
                if last.is_some_and(|p|e.key<=p){return Err(CommitError::Corrupt);}
                visit(e)?;last=Some(e.key);count=count.checked_add(1).ok_or(CommitError::Corrupt)?;
            },
            Node::Branch{children,..}=>{
                todo.try_reserve(children.len()).map_err(|_|ImageError::TooLarge)?;
                todo.extend(children.into_iter().rev());
            }
        }
    }
    if count!=root.count{return Err(CommitError::Corrupt);}Ok((count,seen))
}

/// Walk only reachable RAM-staged pages. An immutable selected page
/// cannot reference a newly staged address. The caller must guarantee
/// that staging addresses are disjoint from ALL selected physical pages.
pub(in crate::commit::authenticated) fn staged_reachable(
    root:Option<PageRef>,staged:&[(u64,Block)],hash:impl Fn(&Block)->[u8;32])
    ->Result<alloc::collections::BTreeSet<u64>,CommitError>{
    let mut seen=alloc::collections::BTreeSet::new();
    let mut todo=Vec::new();
    if let Some(root)=root{todo.try_reserve(1).map_err(|_|ImageError::TooLarge)?;todo.push(root);}
    while let Some(r)=todo.pop(){
        let Ok(i)=staged.binary_search_by_key(&r.address,|p|p.0) else{continue;};
        let page=&staged[i].1;
        if !seen.insert(r.address) || hash(page)!=r.digest{return Err(CommitError::Corrupt);}
        let node=Node::decode(page)?;
        if node.summary()?!=(r.level,r.count,r.first,r.last){return Err(CommitError::Corrupt);}
        if let Node::Branch{children,..}=node{
            todo.try_reserve(children.len()).map_err(|_|ImageError::TooLarge)?;
            todo.extend(children);
        }
    }
    Ok(seen)
}

/// Exact number of immutable pages required by the dense constructor.
/// Reserve both the policy and extent trees before starting migration.
pub(in crate::commit::authenticated) fn dense_layout(a:&Allocator)->Result<(usize,u64),CommitError>{
    let count=a.volumes.values().try_fold(0usize,|sum,v|
        sum.checked_add(v.extents.len()).ok_or(CommitError::Geometry))?;
    let leaves=count.div_ceil(LEAF_MAX);
    let mut width=leaves;
    let mut pages=u64::try_from(width).map_err(|_|CommitError::Geometry)?;
    while width>1{
        width=width.div_ceil(BRANCH_MAX);
        pages=pages.checked_add(u64::try_from(width).map_err(|_|CommitError::Geometry)?)
            .ok_or(CommitError::Geometry)?;
    }
    Ok((leaves,pages))
}

// No temporary snapshot or extent array of the complete allocator.
pub(in crate::commit::authenticated) fn allocator_entries(a:&Allocator)->impl Iterator<Item=Entry>+'_{
    a.volumes.iter().flat_map(|(&volume,v)|v.extents.values().map(move |e|
        Entry{key:Key{volume,logical:e.logical},physical:e.physical,blocks:e.blocks}))
}

/// Bootstrap a densely packed immutable index from an already verified
/// allocator. The total page reservation is derived from actual entries
/// and fanout, not a configurable or fixed maximum tree size. The
/// staging allocator must account for its own new metadata pages outside
/// this snapshot; this function alone is NOT a complete pool publication.
pub fn build_from_allocator(store:&mut impl PageStore,a:&Allocator)->Result<Option<PageRef>,CommitError>{
    let root=build_dense_staged(store,a)?;
    verify_against_allocator(store,root,a)?;
    Ok(root)
}

/// Internal deterministic generator. Every staged page is immediately
/// read back and authenticated by stage(). A migration preview may keep
/// only that last page and its digest, not a second copy of the entire
/// tree. The publishing caller MUST separately verify the complete
/// graph from fresh physical reads after flush and before NV CAS.
pub(in crate::commit::authenticated) fn build_dense_staged(store:&mut impl PageStore,a:&Allocator)
    ->Result<Option<PageRef>,CommitError>{
    let (leaves,pages)=dense_layout(a)?;
    if leaves==0{return Ok(None);}
    let mut refs=Vec::new();refs.try_reserve_exact(leaves).map_err(|_|ImageError::TooLarge)?;
    store.reserve_new(pages)?;
    let mut entries=allocator_entries(a);
    for _ in 0..leaves{
        let mut leaf=Vec::new();leaf.try_reserve_exact(LEAF_MAX).map_err(|_|ImageError::TooLarge)?;
        leaf.extend(entries.by_ref().take(LEAF_MAX));
        refs.push(stage(store,Node::Leaf(leaf))?);
    }
    if entries.next().is_some(){return Err(CommitError::Corrupt);}
    let mut level=0u32;
    while refs.len()>1{
        level=level.checked_add(1).ok_or(CommitError::Geometry)?;
        let mut parents=Vec::new();
        parents.try_reserve_exact(refs.len().div_ceil(BRANCH_MAX)).map_err(|_|ImageError::TooLarge)?;
        for chunk in refs.chunks(BRANCH_MAX){
            let mut children=Vec::new();
            children.try_reserve_exact(chunk.len()).map_err(|_|ImageError::TooLarge)?;
            children.extend_from_slice(chunk);
            parents.push(stage(store,Node::Branch{level,children})?);
        }
        refs=parents;
    }
    Ok(Some(refs.pop().ok_or(CommitError::Corrupt)?))
}

/// The index is not authoritative independently of its pinned root and
/// canonical allocator. This exact comparison rejects omitted, added or
/// substituted extents even if the new tree has internally valid hashes.
/// Volume policies and classifications remain in the canonical map.
pub fn verify_against_allocator(store:&mut impl PageStore,root:Option<PageRef>,a:&Allocator)
    ->Result<(),CommitError>{
    let mut expected=allocator_entries(a);
    verify(store,root,|entry|{
        if expected.next()!=Some(entry){return Err(CommitError::Corrupt);}
        Ok(())
    })?;
    if expected.next().is_some(){return Err(CommitError::Corrupt);}
    Ok(())
}

#[cfg(test)]
mod tests{
    use super::*;
    struct Memory{pages:Vec<Block>,limit:u64,reserved:u64,fail_at:Option<u64>}
    impl PageStore for Memory{
        fn block_count(&self)->u64{self.limit}
        fn read_fresh(&mut self,address:u64,out:&mut Block)->Result<(),CommitError>{
            *out=*self.pages.get(address as usize).ok_or(CommitError::Io)?;Ok(())
        }
        fn reserve_new(&mut self,pages:u64)->Result<(),CommitError>{
            self.reserved=0;
            if pages>self.limit.saturating_sub(self.pages.len() as u64){
                return Err(CommitError::Allocation(crate::Error::NoSpace));
            }
            self.pages.try_reserve_exact(usize::try_from(pages).map_err(|_|ImageError::TooLarge)?)
                .map_err(|_|ImageError::TooLarge)?;
            self.reserved=pages;Ok(())
        }
        fn stage_new(&mut self,page:&Block)->Result<u64,CommitError>{
            let at=self.pages.len() as u64;
            if self.reserved==0 || at>=self.limit{return Err(CommitError::Allocation(crate::Error::NoSpace));}
            if self.fail_at==Some(at){return Err(CommitError::Io);}
            self.reserved-=1;self.pages.push(*page);Ok(at)
        }
        fn sha256(&self,page:&Block)->[u8;32]{
            // Test oracle only: actual authority supplies SHA-256.
            let mut h=[1u8;32];
            for (i,b) in page.iter().enumerate(){h[i%32]=h[i%32].wrapping_mul(31).wrapping_add(*b);}
            h[0]|=1;h
        }
    }
    fn entry(n:u64)->Entry{Entry{key:Key{volume:1,logical:n*2},physical:n+10,blocks:1}}
    #[test]
    fn extent_index_bulk_build_is_dense_and_matches_canonical_allocator(){
        let mut a=Allocator::new(0,1024).unwrap();
        a.create_volume(1,1024).unwrap();
        a.create_volume(3,1024).unwrap();
        for n in 0..300u64{
            a.allocate(if n%2==0{1}else{3},n*2,1,1).unwrap();
        }
        let mut disk=Memory{pages:Vec::new(),limit:4096,reserved:0,fail_at:None};
        let root=build_from_allocator(&mut disk,&a).unwrap().unwrap();
        assert_eq!(disk.reserved,0);
        assert_eq!(root.count,300);
        assert_eq!(disk.pages.len(),300usize.div_ceil(LEAF_MAX)+1);
        verify_against_allocator(&mut disk,Some(root),&a).unwrap();
        let k=Key{volume:3,logical:2};
        let original=lookup(&mut disk,Some(root),k).unwrap().unwrap();
        let changed=Entry{physical:1000,..original};
        let edited=edit(&mut disk,Some(root),k,Some(changed)).unwrap().0;
        assert!(verify_against_allocator(&mut disk,edited,&a).is_err());
        verify_against_allocator(&mut disk,Some(root),&a).unwrap();
        let mut too_small=Memory{pages:Vec::new(),limit:1,reserved:0,fail_at:None};
        assert!(build_from_allocator(&mut too_small,&a).is_err());
        assert!(too_small.pages.is_empty());
    }

    #[test]
    fn extent_index_multilevel_edit_and_root_collapse(){
        let n=(LEAF_MAX*BRANCH_MAX+1) as u64;
        let mut a=Allocator::new(0,n+128).unwrap();
        a.create_volume(1,n*2).unwrap();
        for i in 0..n{a.allocate(1,i*2,1,1).unwrap();}
        let mut disk=Memory{pages:Vec::new(),limit:4096,reserved:0,fail_at:None};
        let root=build_from_allocator(&mut disk,&a).unwrap().unwrap();
        assert_eq!(root.level,2);
        let k=Key{volume:1,logical:0};
        let old=lookup(&mut disk,Some(root),k).unwrap().unwrap();
        let before=disk.pages.len();
        let changed=Entry{physical:n+1,..old};
        let (next,prior)=edit(&mut disk,Some(root),k,Some(changed)).unwrap();
        assert_eq!(prior,Some(old));assert_eq!(disk.pages.len()-before,3);
        assert_eq!(disk.reserved,0);
        assert_eq!(lookup(&mut disk,next,k).unwrap(),Some(changed));
        assert_eq!(lookup(&mut disk,Some(root),k).unwrap(),Some(old));

        // Construct a small valid branch with two sparse leaves. Deleting
        // either sole leaf collapses the root without staging any page.
        let mut small=Memory{pages:Vec::new(),limit:16,reserved:0,fail_at:None};
        small.reserve_new(3).unwrap();
        let x=stage(&mut small,Node::Leaf(alloc::vec![entry(0)])).unwrap();
        let y=stage(&mut small,Node::Leaf(alloc::vec![entry(1)])).unwrap();
        let r=stage(&mut small,Node::Branch{level:1,children:alloc::vec![x,y]}).unwrap();
        let (new,old)=edit(&mut small,Some(r),entry(0).key,None).unwrap();
        assert_eq!(new,Some(y));assert_eq!(old,Some(entry(0)));
        assert_eq!(small.pages.len(),3);
        assert_eq!(edit(&mut small,new,entry(1).key,None).unwrap().0,None);
        assert_eq!(small.pages.len(),3);
        assert_eq!(verify(&mut small,Some(r),|_|Ok(())).unwrap(),2);
    }

    #[test]
    fn extent_index_cow_split_preserves_old_root_and_rejects_torn_page(){
        let mut disk=Memory{pages:Vec::new(),limit:4096,reserved:0,fail_at:None};
        let mut root=None;
        for n in 0..(LEAF_MAX as u64+10){
            let e=entry(n);root=edit(&mut disk,root,e.key,Some(e)).unwrap().0;
            assert_eq!(disk.reserved,0);
        }
        let old=root.unwrap();assert_eq!(old.level,1);
        let mut replacement=entry(3);replacement.physical=999;
        let before=disk.pages.len();
        let (next,prior)=edit(&mut disk,root,replacement.key,Some(replacement)).unwrap();
        assert_eq!(prior,Some(entry(3)));
        assert_eq!(disk.pages.len()-before,2); // leaf + root, not sibling
        assert_eq!(lookup(&mut disk,Some(old),replacement.key).unwrap(),Some(entry(3)));
        assert_eq!(lookup(&mut disk,next,replacement.key).unwrap(),Some(replacement));
        let (deleted,prior)=edit(&mut disk,next,replacement.key,None).unwrap();
        assert_eq!(prior,Some(replacement));
        assert_eq!(lookup(&mut disk,deleted,replacement.key).unwrap(),None);
        let mut seen=Vec::new();
        assert_eq!(verify(&mut disk,deleted,|e|{seen.push(e);Ok(())}).unwrap(),old.count-1);
        assert!(seen.windows(2).all(|p|p[0].key<p[1].key));
        // ENOSPC in a later path page must be detected before staging.
        let before=disk.pages.len();
        disk.limit=before as u64+1;
        assert!(edit(&mut disk,deleted,entry(2).key,Some(Entry{physical:1000,..entry(2)})).is_err());
        assert_eq!(disk.pages.len(),before);
        // An I/O error after a successfully staged leaf leaves the old
        // root and its entire selected path intact.
        disk.limit=4096;disk.fail_at=Some(before as u64+1);
        assert!(edit(&mut disk,deleted,entry(2).key,Some(Entry{physical:1000,..entry(2)})).is_err());
        assert_eq!(disk.pages.len(),before+1);
        assert_eq!(lookup(&mut disk,deleted,entry(2).key).unwrap(),Some(entry(2)));
        let Node::Branch{children,..}=load(&mut disk,deleted.unwrap()).unwrap() else{panic!("branch");};
        disk.pages[children[0].address as usize][20]^=1;
        assert!(verify(&mut disk,deleted,|_|Ok(())).is_err());
    }
}
