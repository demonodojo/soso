//! Offline encrypted catalog transactions. Local B+ splits and immutable
//! node reuse avoid rewriting unrelated metadata. Full namespace validation
//! remains linear; this is not a kernel filesystem writer or a DAC API.
use super::*;
mod overlay_write;
mod partial;
pub(super) mod group;
use partial::Contents;
pub(super) mod root_write;
#[cfg(feature="a2-rollback")]
pub(super) mod ota_write;

#[cfg(test)]
fn tree_nodes(items:usize)->Result<usize,Error>{
    if items==0{return Err(Error::InvalidContext);}
    if items<=encrypted_catalog::CAPACITY{return Ok(1);}
    let mut children=items.div_ceil(encrypted_catalog::CAPACITY);
    let mut total=children;
    let mut level=1u8;
    while children>encrypted_catalog::ROOT_BRANCH_CAPACITY{
        children=children.div_ceil(encrypted_catalog::BRANCH_CAPACITY);
        total=total.checked_add(children).ok_or(Error::InvalidContext)?;
        level=level.checked_add(1).ok_or(Error::InvalidContext)?;
        if level>32{return Err(Error::InvalidContext);}
    }
    total.checked_add(1).ok_or(Error::InvalidContext)
}

fn fresh_tree_id(last:&mut u64)->Result<u64,Error>{
    *last=last.checked_add(1).ok_or(Error::InvalidContext)?;
    Ok(*last)
}

fn branch_child(upper:Key,record:RecordRef)->encrypted_catalog::BranchChild{
    encrypted_catalog::BranchChild{upper,logical:record.logical,
        record:encrypted_catalog::DataRef{slot:record.physical,
            generation:record.generation,digest:record.digest}}
}

fn check_name(name:&str)->Result<(),Error>{
    if name.is_empty() || name.len()>layout::NAME_MAX || name=="." || name==".." || name==".socker-ocultos"
        || name.as_bytes().contains(&0) || name.as_bytes().contains(&b'/')
    {return Err(Error::InvalidContext);}
    Ok(())
}

fn inode_index(items:&[Item],ino:u64)->Result<usize,Error>{
    items.binary_search_by_key(&Key::inode(ino),|i|i.key).map_err(|_|Error::InvalidContext)
}

fn require_dir(items:&[Item],ino:u64)->Result<(),Error>{
    if !matches!(&items[inode_index(items,ino)?].value,
        Value::Inode{file_type:layout::FT_DIR,..})
    {return Err(Error::InvalidContext);}
    Ok(())
}

fn dirent_index(items:&[Item],parent:u64,name:&str)->Option<usize>{
    items.iter().position(|i|i.key.inode==parent &&
        matches!(&i.value,Value::Dirent{name:n,..}|Value::Whiteout{name:n} if n.as_slice()==name.as_bytes()))
}

/// Allocate a dirent key without assuming deletion closes a collision
/// chain. SosoFS directory lookup scans collisions including gaps.
fn dirent_key(items:&[Item],parent:u64,name:&str)->Result<Key,Error>{
    if dirent_index(items,parent,name).is_some(){return Err(Error::InvalidContext);}
    let mut offset=layout::name_hash(name.as_bytes());
    for _ in 0..items.len().saturating_add(2){
        let key=Key{inode:parent,kind:layout::KIND_DIRENT,offset};
        if offset!=u64::MAX && items.binary_search_by_key(&key,|i|i.key).is_err(){return Ok(key);}
        offset=offset.wrapping_add(1);
    }
    Err(Error::InvalidContext)
}

/// Creating a new name explicitly consumes a negative entry; a live
/// entry remains a conflict. The old marker never disappears separately
/// from the new inode/name transaction.
fn create_dirent_key(items:&mut Vec<Item>,parent:u64,name:&str)->Result<Key,Error>{
    if let Some(i)=dirent_index(items,parent,name){
        if !matches!(&items[i].value,Value::Whiteout{..}){return Err(Error::InvalidContext);}
        return Ok(items.remove(i).key);
    }
    dirent_key(items,parent,name)
}

fn touch_dir(items:&mut [Item],ino:u64,mtime:u64)->Result<(),Error>{
    let index=inode_index(items,ino)?;
    let Value::Inode{file_type,mtime:time,..}=&mut items[index].value else{
        return Err(Error::InvalidEnvelope);
    };
    if *file_type!=layout::FT_DIR{return Err(Error::InvalidContext);}
    *time=mtime;
    Ok(())
}

// The data/tree/bitmap emitters share the exact increasing allocation
// prefix. Describe their physical writes without sealing or retaining
// payloads. The final batch is the inactive root slot.
fn catalog_batches(geometry:Geometry,slots:&[u64],generation:u64)->Result<Vec<Vec<u64>>,Error>{
    if generation<2 || slots.is_empty(){return Err(Error::InvalidContext);}
    let mut batches:Vec<Vec<u64>>=Vec::new();
    let mut previous=None;
    let mut group=None;
    for &slot in slots{
        if previous.is_some_and(|p|slot<=p){return Err(Error::Authentication);}
        previous=Some(slot);
        let start=geometry.record_start(slot)?;
        match geometry.layout(){
            Layout::Pairs=>{
                batches.try_reserve(1).map_err(|_|Error::InvalidContext)?;
                let mut batch=Vec::new();
                batch.try_reserve_exact(2).map_err(|_|Error::InvalidContext)?;
                batch.extend([start,start+1]);batches.push(batch);
            },
            Layout::Packed=>{
                let g=geometry.group(slot)?;
                if group!=Some(g){
                    if let Some(old)=group{
                        batches.last_mut().ok_or(Error::Authentication)?.push(geometry.sidecar(old)?);
                    }
                    batches.try_reserve(1).map_err(|_|Error::InvalidContext)?;
                    let mut batch=Vec::new();
                    batch.try_reserve_exact(GROUP_BLOCKS as usize).map_err(|_|Error::InvalidContext)?;
                    batches.push(batch);group=Some(g);
                }
                batches.last_mut().ok_or(Error::Authentication)?.push(start);
            }
        }
    }
    if let Some(g)=group{
        batches.last_mut().ok_or(Error::Authentication)?.push(geometry.sidecar(g)?);
    }
    batches.try_reserve(1).map_err(|_|Error::InvalidContext)?;
    let mut root=Vec::new();root.try_reserve_exact(1).map_err(|_|Error::InvalidContext)?;
    root.push((generation-1)&1);batches.push(root);
    Ok(batches)
}

enum DataInput<'a>{
    Bytes(&'a [u8]),
    Relocate(Child),
    // External authenticated source; never stores plaintext in the plan.
    Stream{source:usize,offset:u64},
    Patch{old:Option<Child>,within:usize,bytes:&'a [u8]},
}

struct DataUpdate<'a>{
    key:Key,
    input:DataInput<'a>,
}

static ZEROS:[u8;BLOCK_SIZE]=[0;BLOCK_SIZE];

/// Take one extent out of the items, checked against the verified graph.
fn take_extent(items:&mut Vec<Item>,graph:&VerifiedGraph,ino:u64,start:u64)->Result<Option<Child>,Error>{
    let k=Key{inode:ino,kind:layout::KIND_EXTENT,offset:start};
    let Ok(i)=items.binary_search_by_key(&k,|i|i.key) else{return Ok(None);};
    let Value::Extent(extent)=items.remove(i).value else{return Err(Error::InvalidEnvelope);};
    let child=Child{kind:block::Kind::Data,owner:ino,
        record:RecordRef{physical:extent.slot,logical:start/BLOCK_SIZE as u64,
            generation:extent.generation,digest:extent.digest}};
    if graph.references().get(&extent.slot)!=Some(&child){return Err(Error::Authentication);}
    Ok(Some(child))
}

/// Replace only the extents a byte range touches. The caller updates the
/// inode. A gap beyond the old end stays sparse.
fn patch_extents<'a>(items:&mut Vec<Item>,graph:&VerifiedGraph,ino:u64,offset:u64,content:&'a [u8])
    ->Result<Vec<DataUpdate<'a>>,Error>{
    let mut updates=Vec::new();
    updates.try_reserve_exact(content.len().div_ceil(BLOCK_SIZE)+1)
        .map_err(|_|Error::InvalidContext)?;
    let mut done=0usize;
    while done<content.len(){
        let pos=offset.checked_add(done as u64).ok_or(Error::InvalidContext)?;
        let start=pos/BLOCK_SIZE as u64*BLOCK_SIZE as u64;
        // The extent codec requires the complete block range
        // to be representable, even for a short EOF tail.
        start.checked_add(BLOCK_SIZE as u64).ok_or(Error::InvalidContext)?;
        let within=(pos-start) as usize;
        let n=(content.len()-done).min(BLOCK_SIZE-within);
        let old=take_extent(items,graph,ino,start)?;
        updates.push(DataUpdate{key:Key{inode:ino,kind:layout::KIND_EXTENT,offset:start},
            input:DataInput::Patch{old,within,bytes:&content[done..done+n]}});
        done+=n;
    }
    Ok(updates)
}

/// Drop what lies beyond a smaller size and clear the tail of the last
/// block, so that growing again never shows the old bytes.
fn cut_extents(items:&mut Vec<Item>,graph:&VerifiedGraph,ino:u64,new_size:u64)
    ->Result<Vec<DataUpdate<'static>>,Error>{
    items.retain(|i|i.key.inode!=ino ||
        !matches!(&i.value,Value::Extent(_)) || i.key.offset<new_size);
    let mut updates=Vec::new();
    let within=(new_size%BLOCK_SIZE as u64) as usize;
    if within!=0{
        let start=new_size-within as u64;
        if let Some(old)=take_extent(items,graph,ino,start)?{
            updates.push(DataUpdate{key:Key{inode:ino,kind:layout::KIND_EXTENT,offset:start},
                input:DataInput::Patch{old:Some(old),within,bytes:&ZEROS[..BLOCK_SIZE-within]}});
        }
    }
    Ok(updates)
}

// Catalog mutations start with no staged records. Extend the exact
// initial data prefix in address order instead of rebuilding a full
// allocation plan for every changed tree node. No writes or reserve
// mutations occur here; plan_bitmap revalidates the complete prefix.
pub(super) struct CatalogSlotCursor{
    geometry:Geometry,next:u64,remaining:u64,floor:u64,
}
impl CatalogSlotCursor{
    pub(super) fn new(geometry:Geometry,plan:&AllocationPlan,floor:u64)->Result<Self,Error>{
        if plan.remaining_physical_blocks<floor{return Err(Error::InvalidContext);}
        let next=match plan.slots.last(){Some(n)=>n.checked_add(1).ok_or(Error::InvalidContext)?,None=>2};
        if next>geometry.slots(){return Err(Error::InvalidContext);}
        Ok(Self{geometry,next,remaining:plan.remaining_physical_blocks,floor})
    }
    pub(super) fn take(&mut self,graph:&VerifiedGraph)->Result<u64,Error>{
        let (per,cost)=match self.geometry.layout(){Layout::Pairs=>(1,2),Layout::Packed=>(RECORDS_PER_GROUP,GROUP_BLOCKS)};
        if graph.root().geometry!=self.geometry.slots() || graph.root().layout!=self.geometry.layout(){
            return Err(Error::Authentication);
        }
        while self.next<self.geometry.slots(){
            // A partial group was already charged by the initial plan
            // or this cursor. On a new group, skip any live reference.
            if (self.next-2)%per==0{
                let end=self.next.checked_add(per).ok_or(Error::InvalidContext)?;
                if graph.references().range(self.next..end).next().is_some(){
                    self.next=end;continue;
                }
                let remaining=self.remaining.checked_sub(cost).ok_or(Error::InvalidContext)?;
                if remaining<self.floor{return Err(Error::InvalidContext);}
                self.remaining=remaining;
            }
            let slot=self.next;self.next+=1;return Ok(slot);
        }
        Err(Error::InvalidContext)
    }
}

impl<D:BlockDevice> Storage<'_,D>{
    fn write_base(&mut self,authority:&mut impl RootAuthority,key:&DataKey,max_slots:u64)
        ->Result<VerifiedGraph,Error>
    {
        self.check()?;
        if self.root_staged || !self.staged.is_empty()
            || self.active.profile!=Profile::Catalog
        {return Err(Error::InvalidContext);}
        let graph=self.verify_current(key,max_slots)?;
        self.check_catalog(authority,&graph,key)?;
        Ok(graph)
    }

    pub(super) fn collect_catalog_items(&mut self,graph:&VerifiedGraph,key:&DataKey)->Result<Vec<Item>,Error>{
        let root=graph.root();
        let mut pending=Vec::new();
        pending.push((root.tree,true));
        let mut items=Vec::new();
        while let Some((r,is_root))=pending.pop(){
            let plain=self.open_verified_record(graph,key,Child{kind:block::Kind::Tree,owner:0,record:r})?;
            let (node,next)=encrypted_catalog::decode_node(&plain,root.geometry,r.generation,is_root)
                .map_err(|_|Error::InvalidEnvelope)?;
            if is_root && next!=graph.next_inode(){return Err(Error::Authentication);}
            match node{
                Node::Leaf(leaf)=>{
                    items.try_reserve(leaf.len()).map_err(|_|Error::InvalidContext)?;
                    items.extend(leaf);
                },
                Node::Branch{children,..}=>{
                    for child in children.iter().rev(){
                        pending.push((RecordRef{physical:child.record.slot,logical:child.logical,
                            generation:child.record.generation,digest:child.record.digest},false));
                    }
                },
            }
        }
        Ok(items)
    }

    /// Partition changed keys by the original child bounds, extending the
    /// final child for appends. Empty subtrees disappear; overfull nodes
    /// split locally. Existing logical identities are retained.
    fn rewrite_children(&mut self,graph:&VerifiedGraph,key:&DataKey,
        children:&[encrypted_catalog::BranchChild],items:&[Item],last_id:&mut u64,
        put:&mut impl FnMut(&mut Self,u64,&[u8;BLOCK_SIZE])->Result<RecordRef,Error>,
        depth:u8)->Result<Vec<encrypted_catalog::BranchChild>,Error>
    {
        if children.is_empty() || depth>32{return Err(Error::InvalidContext);}
        let mut cursor=0;
        let mut out=Vec::new();
        for (i,child) in children.iter().enumerate(){
            let end=if i+1==children.len(){items.len()}else{
                cursor+items[cursor..].partition_point(|item|item.key<=child.upper)
            };
            if end>cursor{
                let record=RecordRef{physical:child.record.slot,logical:child.logical,
                    generation:child.record.generation,digest:child.record.digest};
                out.extend(self.rewrite_nonroot(graph,key,record,&items[cursor..end],
                    last_id,put,depth)?);
            }
            cursor=end;
        }
        Ok(out)
    }

    fn rewrite_nonroot(&mut self,graph:&VerifiedGraph,key:&DataKey,
        record:RecordRef,items:&[Item],last_id:&mut u64,
        put:&mut impl FnMut(&mut Self,u64,&[u8;BLOCK_SIZE])->Result<RecordRef,Error>,
        depth:u8)->Result<Vec<encrypted_catalog::BranchChild>,Error>
    {
        if items.is_empty() || depth>32{return Err(Error::InvalidContext);}
        let root=graph.root();
        let generation=root.generation.checked_add(1).ok_or(Error::InvalidContext)?;
        let plain=self.open_verified_record(graph,key,Child{kind:block::Kind::Tree,owner:0,record})?;
        let (node,next)=encrypted_catalog::decode_node(&plain,root.geometry,record.generation,false)
            .map_err(|_|Error::InvalidEnvelope)?;
        drop(plain);
        if next.is_some(){return Err(Error::Authentication);}
        let mut out=Vec::new();
        match node{
            Node::Leaf(_)=>{
                for (i,chunk) in items.chunks(encrypted_catalog::CAPACITY).enumerate(){
                    let id=if i==0{record.logical}else{fresh_tree_id(last_id)?};
                    let plain=zeroize::Zeroizing::new(encrypted_catalog::encode_leaf(
                        chunk,root.geometry,generation).map_err(|_|Error::InvalidEnvelope)?);
                    let r=put(self,id,&plain)?;
                    out.push(branch_child(chunk.last().ok_or(Error::InvalidContext)?.key,r));
                }
            },
            Node::Branch{level,children}=>{
                let rewritten=self.rewrite_children(graph,key,&children,items,last_id,put,
                    depth.checked_add(1).ok_or(Error::InvalidContext)?)?;
                for (i,chunk) in rewritten.chunks(encrypted_catalog::BRANCH_CAPACITY).enumerate(){
                    let id=if i==0{record.logical}else{fresh_tree_id(last_id)?};
                    let plain=zeroize::Zeroizing::new(encrypted_catalog::encode_branch(
                        level,chunk,root.geometry,generation).map_err(|_|Error::InvalidEnvelope)?);
                    let r=put(self,id,&plain)?;
                    out.push(branch_child(chunk.last().ok_or(Error::InvalidContext)?.upper,r));
                }
            },
        }
        Ok(out)
    }

    /// Keep existing child boundaries and logical identities. Only
    /// modified nodes, their ancestors and local splits require writes.
    /// The planner and executor use the same traversal; full catalog
    /// validation still deliberately scans the entire namespace.
    fn build_catalog_tree(&mut self,graph:&VerifiedGraph,key:&DataKey,
        items:&[Item],next_inode:u64,
        mut emit:impl FnMut(&mut Self,u64,&[u8;BLOCK_SIZE])->Result<RecordRef,Error>,
        forbidden_groups:&BTreeSet<u64>)
        ->Result<(RecordRef,BTreeSet<u64>),Error>
    {
        let root=graph.root();
        let generation=root.generation.checked_add(1).ok_or(Error::InvalidContext)?;
        let old_nodes:BTreeMap<u64,RecordRef>=graph.references().values()
            .filter(|c|c.kind==block::Kind::Tree).map(|c|(c.record.logical,c.record)).collect();
        let mut last_id=*old_nodes.keys().next_back().ok_or(Error::Authentication)?;
        let mut retained=BTreeSet::new();
        let mut put=|storage:&mut Self,logical:u64,plain:&[u8;BLOCK_SIZE]|{
            if let Some(&record)=old_nodes.get(&logical){
                if !forbidden_groups.contains(&storage.geometry.group(record.physical)?){
                    let old_plain=storage.open_verified_record(graph,key,
                        Child{kind:block::Kind::Tree,owner:0,record})?;
                    if &*old_plain==plain{
                        retained.insert(record.physical);
                        return Ok(record);
                    }
                }
            }
            emit(storage,logical,plain)
        };
        let tree=if items.len()<=encrypted_catalog::CAPACITY{
            let plain=zeroize::Zeroizing::new(encrypted_catalog::encode_root_leaf(
                items,root.geometry,generation,next_inode).map_err(|_|Error::InvalidEnvelope)?);
            put(self,root.tree.logical,&plain)?
        }else{
            let plain=self.open_verified_record(graph,key,
                Child{kind:block::Kind::Tree,owner:0,record:root.tree})?;
            let (node,next)=encrypted_catalog::decode_node(&plain,root.geometry,root.tree.generation,true)
                .map_err(|_|Error::InvalidEnvelope)?;
            drop(plain);
            if next!=graph.next_inode(){return Err(Error::Authentication);}
            let (mut level,mut children)=match node{
                Node::Leaf(_)=>{
                    let mut children=Vec::new();
                    for leaf in items.chunks(encrypted_catalog::CAPACITY){
                        let plain=zeroize::Zeroizing::new(encrypted_catalog::encode_leaf(
                            leaf,root.geometry,generation).map_err(|_|Error::InvalidEnvelope)?);
                        let record=put(self,fresh_tree_id(&mut last_id)?,&plain)?;
                        children.push(branch_child(leaf.last().ok_or(Error::InvalidContext)?.key,record));
                    }
                    (1u8,children)
                },
                Node::Branch{level,children}=>(level,self.rewrite_children(graph,key,&children,
                    items,&mut last_id,&mut put,1)?),
            };
            while children.len()>encrypted_catalog::ROOT_BRANCH_CAPACITY{
                let mut parents=Vec::new();
                for chunk in children.chunks(encrypted_catalog::BRANCH_CAPACITY){
                    let plain=zeroize::Zeroizing::new(encrypted_catalog::encode_branch(
                        level,chunk,root.geometry,generation).map_err(|_|Error::InvalidEnvelope)?);
                    let record=put(self,fresh_tree_id(&mut last_id)?,&plain)?;
                    parents.push(branch_child(chunk.last().ok_or(Error::InvalidContext)?.upper,record));
                }
                children=parents;
                level=level.checked_add(1).ok_or(Error::InvalidContext)?;
                if level>32{return Err(Error::InvalidContext);}
            }
            let plain=zeroize::Zeroizing::new(encrypted_catalog::encode_root_branch(
                level,&children,root.geometry,generation,next_inode).map_err(|_|Error::InvalidEnvelope)?);
            put(self,root.tree.logical,&plain)?
        };
        drop(put);
        Ok((tree,retained))
    }

    /// The caller has updated the target inode and removed its old extent
    /// items. Preflight the complete tree, data and bitmap allocation,
    /// including the physical group cost, before staging any disk writes.
    fn commit_catalog_file(&mut self,authority:&mut impl RootAuthority,graph:&VerifiedGraph,
        key:&DataKey,items:Vec<Item>,ino:u64,content:&[u8],next_inode:u64,
        max_slots:u64,min_remaining_physical:u64)->Result<RootPin,Error>
    {
        let mut updates=Vec::new();
        updates.try_reserve_exact(content.len().div_ceil(BLOCK_SIZE)).map_err(|_|Error::InvalidContext)?;
        for (index,chunk) in content.chunks(BLOCK_SIZE).enumerate(){
            updates.push(DataUpdate{key:Key{inode:ino,kind:layout::KIND_EXTENT,
                offset:(index as u64).checked_mul(BLOCK_SIZE as u64).ok_or(Error::InvalidContext)?},
                input:DataInput::Bytes(chunk)});
        }
        self.commit_changes(authority,graph,key,items,&updates,next_inode,
            max_slots,min_remaining_physical,&BTreeSet::new())
    }

    fn commit_changes(&mut self,authority:&mut impl RootAuthority,graph:&VerifiedGraph,
        key:&DataKey,items:Vec<Item>,updates:&[DataUpdate<'_>],next_inode:u64,
        max_slots:u64,min_remaining_physical:u64,forbidden_groups:&BTreeSet<u64>)
        ->Result<RootPin,Error>
    {
        self.commit_changes_stream(authority,graph,key,items,updates,next_inode,max_slots,
            min_remaining_physical,forbidden_groups,Check::Whole,|request,_|{
                if request.is_none(){Ok(())}else{Err(Error::InvalidContext)}
            }).map(|(pin,_)|pin)
    }

    /// Same exact preflight and publication protocol for external
    /// sources. The callback receives one zeroized plaintext block at
    /// a time, or None to revalidate the external pin immediately
    /// before publication. No callback may alter the upper device.
    fn commit_changes_stream(&mut self,authority:&mut impl RootAuthority,graph:&VerifiedGraph,
        key:&DataKey,items:Vec<Item>,updates:&[DataUpdate<'_>],next_inode:u64,
        max_slots:u64,min_remaining_physical:u64,forbidden_groups:&BTreeSet<u64>,check:Check,
        source:impl FnMut(Option<(usize,u64)>,&mut [u8;BLOCK_SIZE])->Result<(),Error>)
        ->Result<(RootPin,VerifiedGraph),Error>
    {
        if items.is_empty() && updates.is_empty(){return Err(Error::InvalidContext);}
        self.commit_contents(authority,graph,key,Contents::Whole(items),updates,next_inode,max_slots,
            min_remaining_physical,forbidden_groups,check,source)
    }

    fn commit_contents(&mut self,authority:&mut impl RootAuthority,graph:&VerifiedGraph,
        key:&DataKey,mut contents:Contents,updates:&[DataUpdate<'_>],next_inode:u64,
        max_slots:u64,min_remaining_physical:u64,forbidden_groups:&BTreeSet<u64>,check:Check,
        mut source:impl FnMut(Option<(usize,u64)>,&mut [u8;BLOCK_SIZE])->Result<(),Error>)
        ->Result<(RootPin,VerifiedGraph),Error>
    {
        let old=graph.root();
        let generation=old.generation.checked_add(1).ok_or(Error::InvalidContext)?;
        let data_count=updates.len();
        if !self.staged.is_empty(){return Err(Error::InvalidContext);}
        let data_plan=self.plan_free_records(authority,graph,data_count,min_remaining_physical)?;
        let floor=min_remaining_physical.max(authority.physical_floor(old,self.geometry.physical_blocks())?);
        let mut cursor=CatalogSlotCursor::new(self.geometry,&data_plan,floor)?;
        // Use temporary nonzero digests solely to validate the namespace
        // and exact planned addresses before any writes. Each is replaced
        // with the actual authenticated digest before encoding the tree.
        for (update,&slot) in updates.iter().zip(&data_plan.slots){
            contents.add_extent(update.key,encrypted_catalog::DataRef{slot,generation,digest:[1;32]})?;
        }
        // A partial change has no full namespace to look at here. It is
        // validated from what was written, before selecting the new root.
        if let Contents::Whole(items)=&mut contents{
            items.sort_by_key(|i|i.key);
            encrypted_catalog::validate_namespace(items,old.geometry,generation,next_inode)
                .map_err(|_|Error::InvalidEnvelope)?;
        }
        #[cfg(test)]
        if self.compare_plans{self.assert_same_plan(graph,key,&mut contents,next_inode);}
        // Plan only changed tree records. Synthetic references use the
        // new generation and exact free slots, so a dirty child cannot
        // compare equal to a committed reference. Allocation prefixes
        // are deterministic under the exclusive lease.
        let mut tree_slots=Vec::new();
        let (_,planned)=self.build_contents(graph,key,&mut contents,next_inode,
            |_storage,logical,_plain|{
                let physical=cursor.take(graph)?;
                tree_slots.try_reserve(1).map_err(|_|Error::InvalidContext)?;
                tree_slots.push(physical);
                Ok(RecordRef{physical,logical,generation,digest:[1;32]})
            },forbidden_groups)?;
        let mut prefix=data_plan.slots.clone();
        prefix.extend(tree_slots.iter().copied());
        // Everything the new generation references, except its bitmap.
        let mut occupied=BTreeSet::new();
        match &contents{
            Contents::Whole(items)=>{
                occupied.insert(0);
                occupied.insert(1);
                for item in items{
                    if let Value::Extent(r)=&item.value{occupied.insert(r.slot);}
                }
                occupied.extend(planned.iter().copied());
            },
            Contents::Part{changes,..}=>{
                occupied.extend(graph.occupied().iter().copied());
                let extents=changes.iter().filter_map(|c|match &c.old{
                    Some(Value::Extent(r))=>Some(r.slot),_=>None});
                let bitmap=graph.references().values().filter(|c|c.kind==block::Kind::Bitmap)
                    .map(|c|c.record.physical);
                for slot in extents.chain(bitmap).chain(planned.iter().copied()){
                    if !occupied.remove(&slot){return Err(Error::Authentication);}
                }
            },
        }
        occupied.extend(prefix.iter().copied());
        let bitmap_plan=self.plan_bitmap(authority,graph,key,&prefix,&occupied,
            min_remaining_physical,forbidden_groups)?;
        let plan=&bitmap_plan.allocation;

        if !forbidden_groups.is_empty(){
            let old_groups:BTreeSet<u64>=graph.references().keys()
                .map(|&s|self.geometry.group(s)).collect::<Result<_,_>>()?;
            let new_groups:BTreeSet<u64>=bitmap_plan.occupied.iter().copied().filter(|&s|s>=2)
                .map(|s|self.geometry.group(s)).collect::<Result<_,_>>()?;
            // Compaction must actually release every selected group and
            // reduce physical allocation; no writes for a losing plan.
            if !new_groups.is_disjoint(forbidden_groups) || new_groups.len()>=old_groups.len(){
                return Err(Error::InvalidContext);
            }
        }

        // Ask the lower device to admit the full schedule BEFORE reading
        // source payloads or sealing/staging any record. Dynamic CoW
        // holds the exclusive map lease and enforces each batch and pin.
        // Raw/legacy devices return false: their existing inner allocation
        // preflight still applies, but no outer reservation is claimed.
        {
            let batches=catalog_batches(self.geometry,&plan.slots,generation)?;
            let mut refs=Vec::new();
            refs.try_reserve_exact(batches.len()).map_err(|_|Error::InvalidContext)?;
            refs.extend(batches.iter().map(|b|b.as_slice()));
            self.sequence_admitted=self.device.begin_write_sequence(&refs)
                .map_err(|_|Error::InvalidContext)?;
        }

        // Stream at most one Packed physical group of ciphertext.
        // The layout determines this buffer size, not file length.
        // Plaintext remains a single zeroized scratch block.
        let packed=self.geometry.layout()==Layout::Packed;
        let mut pending=Vec::new();let mut pending_group=None;
        if packed{
            pending.try_reserve_exact(plan.slots.len().min(RECORDS_PER_GROUP as usize))
                .map_err(|_|Error::InvalidContext)?;
        }
        for (index,update) in updates.iter().enumerate(){
            let slot=plan.slots[index];
            let plain=match &update.input{
                DataInput::Bytes(chunk)=>{
                    let mut plain=zeroize::Zeroizing::new([0;BLOCK_SIZE]);
                    plain[..chunk.len()].copy_from_slice(chunk);
                    plain
                },
                DataInput::Relocate(child)=>self.open_verified_record(graph,key,*child)?,
                DataInput::Stream{source:id,offset}=>{
                    let mut plain=zeroize::Zeroizing::new([0;BLOCK_SIZE]);
                    source(Some((*id,*offset)),&mut plain)?;
                    plain
                },
                DataInput::Patch{old,within,bytes}=>{
                    let end=within.checked_add(bytes.len()).ok_or(Error::InvalidContext)?;
                    if end>BLOCK_SIZE{return Err(Error::InvalidContext);}
                    let mut plain=if let Some(child)=old{
                        self.open_verified_record(graph,key,*child)?
                    }else{zeroize::Zeroizing::new([0;BLOCK_SIZE])};
                    plain[*within..end].copy_from_slice(bytes);
                    plain
                },
            };
            let logical=update.key.offset/BLOCK_SIZE as u64;
            let context=BlockContext{device:old.device,key_epoch:old.key_epoch,
                generation,physical:slot,owner:update.key.inode,logical,kind:block::Kind::Data};
            let record=self.stage_streamed(authority,graph,key,context,&plain,
                &mut pending,&mut pending_group)?;
            contents.set_extent(update.key,encrypted_catalog::DataRef{
                slot:record.physical,generation:record.generation,digest:record.digest})?;
        }
        let mut slots=tree_slots.iter().copied();
        let (tree,actual)=self.build_contents(graph,key,&mut contents,next_inode,
            |storage,logical,plain|storage.stage_streamed(authority,graph,key,BlockContext{
                device:old.device,key_epoch:old.key_epoch,generation,
                physical:slots.next().ok_or(Error::InvalidContext)?,owner:0,logical,
                kind:block::Kind::Tree},plain,&mut pending,&mut pending_group),forbidden_groups)?;
        if slots.next().is_some() || actual!=planned{return Err(Error::Authentication);}
        let bitmap=self.execute_bitmap(authority,graph,key,&bitmap_plan,&mut pending,&mut pending_group)?;
        if packed{self.flush_packed_group(&mut pending,pending_group)?;}
        {
            let mut scratch=zeroize::Zeroizing::new([0;BLOCK_SIZE]);
            source(None,&mut scratch)?;
        }
        let pin=self.active_pin;
        let next=RootCommitment{generation,previous:pin.digest,tree,bitmap,..old};
        let (pin,graph)=self.publish_graph(authority,key,graph,pin,next,max_slots,check)?;
        self.rebind(authority,pin)?;
        Ok((pin,graph))
    }

    /// Offline recovery of authenticated historical contents, never of the
    /// historical counter. The caller must exclusively hold both incarnations
    /// and authorize the exact source and current destination pins.
    pub(super) fn restore_catalog_from<S:BlockDevice>(
        &mut self,authority:&mut impl RootAuthority,key:&DataKey,
        source:&mut Storage<'_,S>,source_authority:&mut impl RootAuthority,
        historical:RootPin,expected:RootPin,max_slots:u64,min_remaining_physical:u64,
    )->Result<RootPin,Error>{
        let result=(||{
            if authority.current()?!=expected || source_authority.current()?!=historical ||
                historical.device!=expected.device || historical.binding!=expected.binding ||
                historical.key_epoch!=expected.key_epoch || historical.generation>=expected.generation ||
                self.geometry!=source.geometry{return Err(Error::Authentication);}
            let live=self.write_base(authority,key,max_slots)?;
            let retained=source.write_base(source_authority,key,max_slots)?;
            let mut next=live.next_inode().ok_or(Error::Authentication)?
                .max(retained.next_inode().ok_or(Error::Authentication)?);
            // Preserve continuously live identities. A deleted inode must
            // acquire a fresh identity, including all its hardlinks.
            let mut remap=BTreeMap::new();
            for &ino in retained.inodes(){
                let id=if live.inodes().contains(&ino){ino}else{
                    let id=next;next=next.checked_add(1).ok_or(Error::InvalidContext)?;id
                };
                remap.insert(ino,id);
            }
            if remap.get(&layout::ROOT_INODE)!=Some(&layout::ROOT_INODE){
                return Err(Error::Authentication);
            }
            let mut items=Vec::new();
            let mut updates=Vec::new();
            let mut children=Vec::new();
            let historical_items=source.collect_catalog_items(&retained,key)?;
            items.try_reserve(historical_items.len()).map_err(|_|Error::InvalidContext)?;
            for mut item in historical_items{
                let old_ino=item.key.inode;
                item.key.inode=*remap.get(&old_ino).ok_or(Error::Authentication)?;
                match &mut item.value{
                    Value::Dirent{child,..}=>{
                        *child=*remap.get(child).ok_or(Error::Authentication)?;
                    },
                    Value::Extent(extent)=>{
                        let child=*retained.references().get(&extent.slot).ok_or(Error::Authentication)?;
                        if child.kind!=block::Kind::Data || child.owner!=old_ino ||
                            child.record.logical!=item.key.offset/BLOCK_SIZE as u64 ||
                            child.record.generation!=extent.generation || child.record.digest!=extent.digest{
                            return Err(Error::Authentication);
                        }
                        children.try_reserve(1).map_err(|_|Error::InvalidContext)?;
                        updates.try_reserve(1).map_err(|_|Error::InvalidContext)?;
                        updates.push(DataUpdate{key:item.key,input:DataInput::Stream{
                            source:children.len(),offset:0}});
                        children.push(child);
                        continue;
                    },
                    _=>{},
                }
                items.push(item);
            }
            self.commit_changes_stream(authority,&live,key,items,&updates,next,max_slots,
                min_remaining_physical,&BTreeSet::new(),Check::Whole,|request,out|{
                    if source_authority.current()?!=historical{return Err(Error::Authentication);}
                    if let Some((id,offset))=request{
                        if offset!=0{return Err(Error::InvalidContext);}
                        let child=*children.get(id).ok_or(Error::Authentication)?;
                        let plain=source.open_verified_record(&retained,key,child)?;
                        out.copy_from_slice(&plain[..]);
                    }else{
                        source.verify_current(key,max_slots)?;
                        if source_authority.current()?!=historical{return Err(Error::Authentication);}
                    }
                    Ok(())
                }).map(|(pin,_)|pin)
        })();if result.is_err(){self.fenced=true;}result
    }

    /// Evacuate selected live packed groups, retaining all other
    /// unchanged records where possible. Refuses a plan that cannot
    /// release the selected groups and improve total free physical space.
    /// Full old generation remains reachable until the authority CAS.
    pub fn compact_catalog_groups(&mut self,authority:&mut impl RootAuthority,key:&DataKey,
        groups:&[u64],max_slots:u64,min_remaining_physical:u64)->Result<RootPin,Error>
    {
        let result=(||{
            let graph=self.write_base(authority,key,max_slots)?;
            if self.geometry.layout()!=Layout::Packed || groups.is_empty(){
                return Err(Error::InvalidContext);
            }
            let forbidden:BTreeSet<u64>=groups.iter().copied().collect();
            let live:BTreeSet<u64>=graph.references().keys().map(|&s|self.geometry.group(s))
                .collect::<Result<_,_>>()?;
            if forbidden.len()!=groups.len() || !forbidden.is_subset(&live){
                return Err(Error::InvalidContext);
            }
            let next_inode=graph.next_inode().ok_or(Error::Authentication)?;
            let mut items=self.collect_catalog_items(&graph,key)?;
            let mut updates=Vec::new();
            for item in &items{
                if let Value::Extent(extent)=&item.value{
                    if forbidden.contains(&self.geometry.group(extent.slot)?){
                        let child=*graph.references().get(&extent.slot).ok_or(Error::Authentication)?;
                        if child.kind!=block::Kind::Data || child.owner!=item.key.inode
                            || child.record.logical!=item.key.offset/BLOCK_SIZE as u64
                            || child.record.generation!=extent.generation || child.record.digest!=extent.digest
                        {return Err(Error::Authentication);}
                        updates.push(DataUpdate{key:item.key,input:DataInput::Relocate(child)});
                    }
                }
            }
            let moved:BTreeSet<Key>=updates.iter().map(|u|u.key).collect();
            items.retain(|i|!moved.contains(&i.key));
            self.commit_changes(authority,&graph,key,items,&updates,next_inode,max_slots,
                min_remaining_physical,&forbidden)
        })();
        if result.is_err(){self.fenced=true;}
        result
    }

    /// A change that keeps a block but not the bytes of it in use, which no
    /// caller makes. Not exposed in production builds.
    #[cfg(test)]
    pub(super) fn set_size_only_for_test(&mut self,authority:&mut impl RootAuthority,key:&DataKey,
        ino:u64,new:u64,max_slots:u64)->Result<(),Error>
    {
        let graph=self.write_base(authority,key,max_slots)?;
        let next=graph.next_inode().ok_or(Error::Authentication)?;
        let mut items=self.collect_catalog_items(&graph,key)?;
        let index=inode_index(&items,ino)?;
        let Value::Inode{size,..}=&mut items[index].value else{return Err(Error::InvalidEnvelope);};
        *size=new;
        let (_,graph)=self.commit_changes_stream(authority,&graph,key,items,&[],next,max_slots,0,
            &BTreeSet::new(),Check::Changes,|_,_|Ok(()))?;
        if graph!=self.verify_current(key,max_slots)?{return Err(Error::Authentication);}
        Ok(())
    }

    /// Construct a broad authenticated directory in a single fixture
    /// transaction, rather than performing hundreds of full validations.
    /// Not exposed in production builds.
    #[cfg(test)]
    pub(super) fn seed_empty_files_for_test(&mut self,authority:&mut impl RootAuthority,key:&DataKey,
        parent:u64,count:usize,permissions:layout::InodePermissions,max_slots:u64)
        ->Result<RootPin,Error>
    {
        let graph=self.write_base(authority,key,max_slots)?;
        let mut next=graph.next_inode().ok_or(Error::Authentication)?;
        let mut items=self.collect_catalog_items(&graph,key)?;
        require_dir(&items,parent)?;
        items.try_reserve(count.checked_mul(2).ok_or(Error::InvalidContext)?)
            .map_err(|_|Error::InvalidContext)?;
        for i in 0..count{
            let name=alloc::format!("file-{i:05}");
            let entry=dirent_key(&items,parent,&name)?;
            let ino=next;
            next=next.checked_add(1).ok_or(Error::InvalidContext)?;
            items.push(Item{key:entry,value:Value::Dirent{child:ino,name:name.into_bytes()}});
            items.push(Item{key:Key::inode(ino),value:Value::Inode{file_type:layout::FT_FILE,
                size:0,mtime:1,nlink:1,permissions}});
            items.sort_by_key(|i|i.key);
        }
        self.commit_changes(authority,&graph,key,items,&[],next,max_slots,0,&BTreeSet::new())
    }

    /// Privileged offline creation of a regular file. This is intentionally
    /// not an unprivileged path/DAC interface. The supplied floor protects
    /// this transaction's physical capacity, not a persistent volume quota.
    pub fn create_catalog_file(&mut self,authority:&mut impl RootAuthority,key:&DataKey,
        parent:u64,name:&str,permissions:layout::InodePermissions,mtime:u64,content:&[u8],
        max_slots:u64,min_remaining_physical:u64)->Result<(u64,RootPin),Error>
    {
        let result=(||{
            check_name(name)?;
            let graph=self.write_base(authority,key,max_slots)?;
            let ino=graph.next_inode().ok_or(Error::Authentication)?;
            let next_inode=ino.checked_add(1).ok_or(Error::InvalidContext)?;
            let mut items=self.collect_catalog_items(&graph,key)?;
            require_dir(&items,parent)?;
            let key_dirent=create_dirent_key(&mut items,parent,name)?;
            touch_dir(&mut items,parent,mtime)?;
            items.try_reserve(2).map_err(|_|Error::InvalidContext)?;
            items.push(Item{key:key_dirent,
                value:Value::Dirent{child:ino,name:name.as_bytes().to_vec()}});
            items.push(Item{key:Key::inode(ino),value:Value::Inode{file_type:layout::FT_FILE,
                size:u64::try_from(content.len()).map_err(|_|Error::InvalidContext)?,
                mtime,nlink:1,permissions}});
            let pin=self.commit_catalog_file(authority,&graph,key,items,ino,content,next_inode,
                max_slots,min_remaining_physical)?;
            Ok((ino,pin))
        })();
        if result.is_err(){self.fenced=true;}
        result
    }

    /// Create an empty directory in one privileged offline transaction.
    pub fn create_catalog_directory(&mut self,authority:&mut impl RootAuthority,key:&DataKey,
        parent:u64,name:&str,permissions:layout::InodePermissions,mtime:u64,
        max_slots:u64,min_remaining_physical:u64)->Result<(u64,RootPin),Error>
    {
        let result=(||{
            check_name(name)?;
            let graph=self.write_base(authority,key,max_slots)?;
            let ino=graph.next_inode().ok_or(Error::Authentication)?;
            let next_inode=ino.checked_add(1).ok_or(Error::InvalidContext)?;
            let mut items=self.collect_catalog_items(&graph,key)?;
            require_dir(&items,parent)?;
            let key_dirent=create_dirent_key(&mut items,parent,name)?;
            touch_dir(&mut items,parent,mtime)?;
            items.try_reserve(2).map_err(|_|Error::InvalidContext)?;
            items.push(Item{key:key_dirent,value:Value::Dirent{child:ino,name:name.as_bytes().to_vec()}});
            items.push(Item{key:Key::inode(ino),value:Value::Inode{file_type:layout::FT_DIR,
                size:0,mtime,nlink:1,permissions}});
            let pin=self.commit_catalog_file(authority,&graph,key,items,ino,&[],next_inode,
                max_slots,min_remaining_physical)?;
            Ok((ino,pin))
        })();
        if result.is_err(){self.fenced=true;}
        result
    }

    /// Add a regular-file hard link without copying the data records.
    /// No directory or symlink hard links in this experimental profile.
    pub fn link_catalog_file(&mut self,authority:&mut impl RootAuthority,key:&DataKey,
        ino:u64,parent:u64,name:&str,mtime:u64,max_slots:u64,min_remaining_physical:u64)
        ->Result<RootPin,Error>
    {
        let result=(||{
            check_name(name)?;
            let graph=self.write_base(authority,key,max_slots)?;
            let next_inode=graph.next_inode().ok_or(Error::Authentication)?;
            let mut items=self.collect_catalog_items(&graph,key)?;
            require_dir(&items,parent)?;
            let key_dirent=create_dirent_key(&mut items,parent,name)?;
            let index=inode_index(&items,ino)?;
            let Value::Inode{file_type,nlink,..}=&mut items[index].value else{
                return Err(Error::InvalidEnvelope);
            };
            if *file_type!=layout::FT_FILE{return Err(Error::InvalidContext);}
            *nlink=nlink.checked_add(1).ok_or(Error::InvalidContext)?;
            touch_dir(&mut items,parent,mtime)?;
            items.try_reserve(1).map_err(|_|Error::InvalidContext)?;
            items.push(Item{key:key_dirent,value:Value::Dirent{child:ino,name:name.as_bytes().to_vec()}});
            self.commit_catalog_file(authority,&graph,key,items,ino,&[],next_inode,
                max_slots,min_remaining_physical)
        })();
        if result.is_err(){self.fenced=true;}
        result
    }

    /// Remove one name (empty directory only). Retain regular-file data
    /// until its last hard link is removed. next_inode is never reduced.
    pub fn unlink_catalog_entry(&mut self,authority:&mut impl RootAuthority,key:&DataKey,
        parent:u64,name:&str,mtime:u64,max_slots:u64,min_remaining_physical:u64)
        ->Result<RootPin,Error>
    {
        let result=(||{
            check_name(name)?;
            let graph=self.write_base(authority,key,max_slots)?;
            let next_inode=graph.next_inode().ok_or(Error::Authentication)?;
            let mut items=self.collect_catalog_items(&graph,key)?;
            require_dir(&items,parent)?;
            let index=dirent_index(&items,parent,name).ok_or(Error::InvalidContext)?;
            let Value::Dirent{child,..}=items.remove(index).value else{
                return Err(Error::InvalidEnvelope);
            };
            let index=inode_index(&items,child)?;
            let Value::Inode{file_type,nlink,..}=&items[index].value else{
                return Err(Error::InvalidEnvelope);
            };
            let kind=*file_type;
            let links=*nlink;
            if child==layout::ROOT_INODE || links==0{return Err(Error::InvalidContext);}
            if kind==layout::FT_DIR && items.iter().any(|i|i.key.inode==child &&
                matches!(&i.value,Value::Dirent{..}|Value::Whiteout{..}))
            {return Err(Error::InvalidContext);}
            if links>1{
                if kind!=layout::FT_FILE{return Err(Error::InvalidEnvelope);}
                let Value::Inode{nlink,..}=&mut items[index].value else{
                    return Err(Error::InvalidEnvelope);
                };
                *nlink-=1;
            }else{
                items.retain(|i|i.key.inode!=child);
            }
            touch_dir(&mut items,parent,mtime)?;
            self.commit_catalog_file(authority,&graph,key,items,child,&[],next_inode,
                max_slots,min_remaining_physical)
        })();
        if result.is_err(){self.fenced=true;}
        result
    }

    /// Move one name without overwriting an existing destination.
    /// Full namespace validation rejects moving a directory beneath
    /// itself or any descendant before the first physical write.
    pub fn rename_catalog_entry(&mut self,authority:&mut impl RootAuthority,key:&DataKey,
        old_parent:u64,old_name:&str,new_parent:u64,new_name:&str,mtime:u64,
        max_slots:u64,min_remaining_physical:u64)->Result<RootPin,Error>
    {
        let result=(||{
            check_name(old_name)?;
            check_name(new_name)?;
            let graph=self.write_base(authority,key,max_slots)?;
            let next_inode=graph.next_inode().ok_or(Error::Authentication)?;
            let mut items=self.collect_catalog_items(&graph,key)?;
            require_dir(&items,old_parent)?;
            require_dir(&items,new_parent)?;
            let index=dirent_index(&items,old_parent,old_name).ok_or(Error::InvalidContext)?;
            let Value::Dirent{child,..}=items.remove(index).value else{
                return Err(Error::InvalidEnvelope);
            };
            let key_dirent=dirent_key(&items,new_parent,new_name)?;
            touch_dir(&mut items,old_parent,mtime)?;
            touch_dir(&mut items,new_parent,mtime)?;
            items.push(Item{key:key_dirent,
                value:Value::Dirent{child,name:new_name.as_bytes().to_vec()}});
            self.commit_catalog_file(authority,&graph,key,items,child,&[],next_inode,
                max_slots,min_remaining_physical)
        })();
        if result.is_err(){self.fenced=true;}
        result
    }

    /// Privileged offline replacement/truncate of one existing regular
    /// inode. Names, permissions and hardlinks remain unchanged. Other
    /// files retain their immutable authenticated extent references.
    pub fn replace_catalog_file(&mut self,authority:&mut impl RootAuthority,key:&DataKey,
        ino:u64,mtime:u64,content:&[u8],max_slots:u64,min_remaining_physical:u64)
        ->Result<RootPin,Error>
    {
        let result=(||{
            let graph=self.write_base(authority,key,max_slots)?;
            let next_inode=graph.next_inode().ok_or(Error::Authentication)?;
            let mut items=self.collect_catalog_items(&graph,key)?;
            let index=items.binary_search_by_key(&Key::inode(ino),|i|i.key)
                .map_err(|_|Error::InvalidContext)?;
            let Value::Inode{file_type,size,mtime:time,..}=&mut items[index].value else{
                return Err(Error::InvalidEnvelope);
            };
            if *file_type!=layout::FT_FILE{return Err(Error::InvalidContext);}
            *size=u64::try_from(content.len()).map_err(|_|Error::InvalidContext)?;
            *time=mtime;
            items.retain(|i|!(i.key.inode==ino && matches!(&i.value,Value::Extent(_))));
            self.commit_catalog_file(authority,&graph,key,items,ino,content,next_inode,
                max_slots,min_remaining_physical)
        })();
        if result.is_err(){self.fenced=true;}
        result
    }
}

#[cfg(test)]
mod tests{
    use super::*;
    #[test]
    fn tree_budget_matches_root_and_internal_capacities(){
        let leaf=encrypted_catalog::CAPACITY;
        let root=encrypted_catalog::ROOT_BRANCH_CAPACITY;
        assert!(tree_nodes(0).is_err());
        assert_eq!(tree_nodes(1).unwrap(),1);
        assert_eq!(tree_nodes(leaf).unwrap(),1);
        assert_eq!(tree_nodes(leaf+1).unwrap(),3);
        assert_eq!(tree_nodes(leaf*root).unwrap(),root+1);
        let children=root+1;
        assert_eq!(tree_nodes(leaf*root+1).unwrap(),
            children+children.div_ceil(encrypted_catalog::BRANCH_CAPACITY)+1);
    }
}
