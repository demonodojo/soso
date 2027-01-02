//! Changes planned from the items they touch instead of the whole catalog.
//!
//! The new tree is exactly the one `build_catalog_tree` gives for the full
//! list of items: same node bounds, splits and logical identities. Here a
//! subtree without changes is neither opened nor listed. The publication
//! still reads back all the metadata and validates the whole namespace, so a
//! mistake here cannot select a wrong catalog.
use super::*;
use alloc::boxed::Box;

/// One item before and after. `old` is what the tree must hold now.
#[derive(Clone)]
pub(super) struct Change{pub(super) key:Key,pub(super) old:Option<Value>,pub(super) new:Option<Value>}

/// Tree nodes already authenticated by this change, each opened once.
#[derive(Default)]
pub(super) struct Opened(BTreeMap<u64,Box<zeroize::Zeroizing<[u8;BLOCK_SIZE]>>>);

impl Opened{
    pub(super) fn len(&self)->usize{self.0.len()}
}

/// The catalog that a transaction publishes.
pub(super) enum Contents{
    Whole(Vec<Item>),
    Part{changes:Vec<Change>,nodes:Opened},
}
impl Contents{
    /// Set an extent, which the first time must not be there.
    pub(super) fn add_extent(&mut self,key:Key,extent:encrypted_catalog::DataRef)->Result<(),Error>{
        let value=Value::Extent(extent);
        match self{
            Self::Whole(items)=>{
                items.try_reserve(1).map_err(|_|Error::InvalidContext)?;
                items.push(Item{key,value});
            },
            Self::Part{changes,..}=>match changes.binary_search_by_key(&key,|c|c.key){
                Ok(i)=>{
                    if changes[i].new.is_some(){return Err(Error::InvalidEnvelope);}
                    changes[i].new=Some(value);
                },
                Err(i)=>{
                    changes.try_reserve(1).map_err(|_|Error::InvalidContext)?;
                    changes.insert(i,Change{key,old:None,new:Some(value)});
                },
            },
        }
        Ok(())
    }
    pub(super) fn set_extent(&mut self,key:Key,extent:encrypted_catalog::DataRef)->Result<(),Error>{
        let value=match self{
            Self::Whole(items)=>{
                let i=items.binary_search_by_key(&key,|i|i.key).map_err(|_|Error::InvalidEnvelope)?;
                &mut items[i].value
            },
            Self::Part{changes,..}=>{
                let i=changes.binary_search_by_key(&key,|c|c.key).map_err(|_|Error::InvalidEnvelope)?;
                changes[i].new.as_mut().ok_or(Error::InvalidEnvelope)?
            },
        };
        *value=Value::Extent(extent);
        Ok(())
    }
}

/// What turns `before` into `after`, by key.
pub(super) fn differences(before:BTreeMap<Key,Value>,mut after:Vec<Item>)->Result<Vec<Change>,Error>{
    after.sort_by_key(|i|i.key);
    if after.windows(2).any(|p|p[0].key==p[1].key){return Err(Error::InvalidEnvelope);}
    let mut out=Vec::new();
    out.try_reserve(before.len()+after.len()).map_err(|_|Error::InvalidContext)?;
    let mut old=before.into_iter().peekable();
    for item in after{
        while let Some((key,value))=old.next_if(|o|o.0<item.key){
            out.push(Change{key,old:Some(value),new:None});
        }
        let prior=old.next_if(|o|o.0==item.key).map(|o|o.1);
        if prior.as_ref()!=Some(&item.value){
            out.push(Change{key:item.key,old:prior,new:Some(item.value)});
        }
    }
    out.extend(old.map(|(key,value)|Change{key,old:Some(value),new:None}));
    Ok(out)
}

/// Apply the changes that fall in one leaf, or in the whole list.
pub(super) fn merge(items:Vec<Item>,changes:&[Change])->Result<Vec<Item>,Error>{
    let mut out=Vec::new();
    out.try_reserve(items.len()+changes.len()).map_err(|_|Error::InvalidContext)?;
    let mut items=items.into_iter().peekable();
    for change in changes{
        while let Some(item)=items.next_if(|i|i.key<change.key){out.push(item);}
        if items.next_if(|i|i.key==change.key).map(|i|i.value)!=change.old{return Err(Error::Authentication);}
        if let Some(value)=&change.new{out.push(Item{key:change.key,value:value.clone()});}
    }
    out.extend(items);
    Ok(out)
}

/// The rewrite of one tree: what it has used and what it leaves behind.
struct Rewrite<'a>{
    graph:&'a VerifiedGraph,key:&'a DataKey,nodes:&'a mut Opened,
    generation:u64,last_id:u64,
    /// Records of the old tree that the new one does not reference.
    dropped:BTreeSet<u64>,
}
impl Rewrite<'_>{
    fn put<'d,D:BlockDevice>(&mut self,storage:&mut Storage<'d,D>,old:Option<RecordRef>,plain:&[u8;BLOCK_SIZE],
        emit:&mut impl FnMut(&mut Storage<'d,D>,u64,&[u8;BLOCK_SIZE])->Result<RecordRef,Error>)
        ->Result<RecordRef,Error>
    {
        let Some(old)=old else{return emit(storage,fresh_tree_id(&mut self.last_id)?,plain);};
        if storage.open_node(self.graph,self.key,self.nodes,old)?==plain{return Ok(old);}
        self.dropped.insert(old.physical);
        emit(storage,old.logical,plain)
    }
    // The first piece keeps the identity of the node, if it had one.
    fn leaves<'d,D:BlockDevice>(&mut self,storage:&mut Storage<'d,D>,mut old:Option<RecordRef>,items:&[Item],
        emit:&mut impl FnMut(&mut Storage<'d,D>,u64,&[u8;BLOCK_SIZE])->Result<RecordRef,Error>)
        ->Result<Vec<encrypted_catalog::BranchChild>,Error>
    {
        let mut out=Vec::new();
        for chunk in items.chunks(encrypted_catalog::CAPACITY){
            let plain=zeroize::Zeroizing::new(encrypted_catalog::encode_leaf(
                chunk,self.graph.root().geometry,self.generation).map_err(|_|Error::InvalidEnvelope)?);
            let record=self.put(storage,old.take(),&plain,emit)?;
            out.push(branch_child(chunk.last().ok_or(Error::InvalidContext)?.key,record));
        }
        Ok(out)
    }
    fn branches<'d,D:BlockDevice>(&mut self,storage:&mut Storage<'d,D>,mut old:Option<RecordRef>,level:u8,
        children:&[encrypted_catalog::BranchChild],
        emit:&mut impl FnMut(&mut Storage<'d,D>,u64,&[u8;BLOCK_SIZE])->Result<RecordRef,Error>)
        ->Result<Vec<encrypted_catalog::BranchChild>,Error>
    {
        let mut out=Vec::new();
        for chunk in children.chunks(encrypted_catalog::BRANCH_CAPACITY){
            let plain=zeroize::Zeroizing::new(encrypted_catalog::encode_branch(
                level,chunk,self.graph.root().geometry,self.generation).map_err(|_|Error::InvalidEnvelope)?);
            let record=self.put(storage,old.take(),&plain,emit)?;
            out.push(branch_child(chunk.last().ok_or(Error::InvalidContext)?.upper,record));
        }
        Ok(out)
    }
    /// Only the children that some change falls in are rewritten. The last
    /// one also takes whatever goes after the end of the node.
    fn children<'d,D:BlockDevice>(&mut self,storage:&mut Storage<'d,D>,
        children:&[encrypted_catalog::BranchChild],changes:&[Change],
        emit:&mut impl FnMut(&mut Storage<'d,D>,u64,&[u8;BLOCK_SIZE])->Result<RecordRef,Error>,
        depth:u8)->Result<Vec<encrypted_catalog::BranchChild>,Error>
    {
        if children.is_empty() || depth>32{return Err(Error::InvalidContext);}
        let mut rest=changes;
        let mut out=Vec::new();
        for (i,child) in children.iter().enumerate(){
            let count=if i+1==children.len(){rest.len()}else{
                rest.partition_point(|c|c.key<=child.upper)
            };
            let (mine,next)=rest.split_at(count);rest=next;
            if mine.is_empty(){out.push(*child);continue;}
            let record=RecordRef{physical:child.record.slot,logical:child.logical,
                generation:child.record.generation,digest:child.record.digest};
            let (node,next_inode)=storage.read_node(self.graph,self.key,self.nodes,record,false)?;
            if next_inode.is_some(){return Err(Error::Authentication);}
            let rewritten=match node{
                Node::Leaf(items)=>self.leaves(storage,Some(record),&merge(items,mine)?,emit)?,
                Node::Branch{level,children}=>{
                    let children=self.children(storage,&children,mine,emit,depth+1)?;
                    self.branches(storage,Some(record),level,&children,emit)?
                },
            };
            if rewritten.is_empty(){self.dropped.insert(record.physical);}
            out.extend(rewritten);
        }
        Ok(out)
    }
}

impl<D:BlockDevice> Storage<'_,D>{
    fn open_node<'n>(&mut self,graph:&VerifiedGraph,key:&DataKey,nodes:&'n mut Opened,record:RecordRef)
        ->Result<&'n [u8;BLOCK_SIZE],Error>
    {
        let child=Child{kind:block::Kind::Tree,owner:0,record};
        if graph.references().get(&record.physical)!=Some(&child){return Err(Error::Authentication);}
        if !nodes.0.contains_key(&record.physical){
            let plain=self.open_verified_record(graph,key,child)?;
            nodes.0.insert(record.physical,Box::new(plain));
        }
        nodes.0.get(&record.physical).map(|plain|&***plain).ok_or(Error::Authentication)
    }
    pub(super) fn read_node(&mut self,graph:&VerifiedGraph,key:&DataKey,nodes:&mut Opened,record:RecordRef,is_root:bool)
        ->Result<(Node,Option<u64>),Error>
    {
        encrypted_catalog::decode_node(self.open_node(graph,key,nodes,record)?,graph.root().geometry,
            record.generation,is_root).map_err(|_|Error::InvalidEnvelope)
    }

    /// Add to `found` every item between two keys, both included.
    pub(super) fn load_items(&mut self,graph:&VerifiedGraph,key:&DataKey,nodes:&mut Opened,
        lower:Key,upper:Key,found:&mut BTreeMap<Key,Value>)->Result<(),Error>
    {
        let mut pending=Vec::new();
        pending.push((graph.root().tree,true));
        while let Some((record,is_root))=pending.pop(){
            let (node,next)=self.read_node(graph,key,nodes,record,is_root)?;
            if is_root && next!=graph.next_inode(){return Err(Error::Authentication);}
            match node{
                Node::Leaf(items)=>found.extend(items.into_iter()
                    .filter(|i|i.key>=lower && i.key<=upper).map(|i|(i.key,i.value))),
                Node::Branch{children,..}=>{
                    let start=children.partition_point(|c|c.upper<lower);
                    let end=children.partition_point(|c|c.upper<upper);
                    for child in children.iter().take(end+1).skip(start){
                        pending.push((RecordRef{physical:child.record.slot,logical:child.logical,
                            generation:child.record.generation,digest:child.record.digest},false));
                    }
                },
            }
        }
        Ok(())
    }

    /// The new tree, and the records of the old one that it leaves out. The
    /// result must not fit in one leaf: that is for `build_catalog_tree`.
    pub(super) fn build_partial_tree(&mut self,graph:&VerifiedGraph,key:&DataKey,nodes:&mut Opened,
        changes:&[Change],next_inode:u64,
        mut emit:impl FnMut(&mut Self,u64,&[u8;BLOCK_SIZE])->Result<RecordRef,Error>)
        ->Result<(RecordRef,BTreeSet<u64>),Error>
    {
        let root=graph.root();
        let last_id=graph.references().values().filter(|c|c.kind==block::Kind::Tree)
            .map(|c|c.record.logical).max().ok_or(Error::Authentication)?;
        let mut work=Rewrite{graph,key,nodes,last_id,dropped:BTreeSet::new(),
            generation:root.generation.checked_add(1).ok_or(Error::InvalidContext)?};
        let (node,next)=self.read_node(graph,key,work.nodes,root.tree,true)?;
        if next!=graph.next_inode(){return Err(Error::Authentication);}
        let (mut level,mut children)=match node{
            Node::Leaf(items)=>(1u8,work.leaves(self,None,&merge(items,changes)?,&mut emit)?),
            Node::Branch{level,children}=>(level,work.children(self,&children,changes,&mut emit,1)?),
        };
        while children.len()>encrypted_catalog::ROOT_BRANCH_CAPACITY{
            children=work.branches(self,None,level,&children,&mut emit)?;
            level=level.checked_add(1).ok_or(Error::InvalidContext)?;
            if level>32{return Err(Error::InvalidContext);}
        }
        let plain=zeroize::Zeroizing::new(encrypted_catalog::encode_root_branch(
            level,&children,root.geometry,work.generation,next_inode).map_err(|_|Error::InvalidEnvelope)?);
        let tree=work.put(self,Some(root.tree),&plain,&mut emit)?;
        Ok((tree,work.dropped))
    }

    /// Build the tree of either kind of contents. The set holds the old
    /// tree records that stay for `Whole`, and those that go for `Part`.
    pub(super) fn build_contents(&mut self,graph:&VerifiedGraph,key:&DataKey,contents:&mut Contents,
        next_inode:u64,emit:impl FnMut(&mut Self,u64,&[u8;BLOCK_SIZE])->Result<RecordRef,Error>,
        forbidden_groups:&BTreeSet<u64>)->Result<(RecordRef,BTreeSet<u64>),Error>
    {
        match contents{
            Contents::Whole(items)=>self.build_catalog_tree(graph,key,items,next_inode,emit,forbidden_groups),
            Contents::Part{changes,nodes}=>{
                if !forbidden_groups.is_empty(){return Err(Error::InvalidContext);}
                self.build_partial_tree(graph,key,nodes,changes,next_inode,emit)
            },
        }
    }

    /// Both ways of planning must write the same nodes, in the same order.
    #[cfg(test)]
    pub(super) fn assert_same_plan(&mut self,graph:&VerifiedGraph,key:&DataKey,contents:&mut Contents,next_inode:u64){
        let Contents::Part{changes,nodes}=contents else{return;};
        let generation=graph.root().generation+1;
        let free:Vec<u64>=(2..graph.root().geometry).filter(|s|!graph.is_occupied(*s)).collect();
        let items=merge(self.collect_catalog_items(graph,key).unwrap(),changes).unwrap();
        encrypted_catalog::validate_namespace(&items,graph.root().geometry,generation,next_inode).unwrap();
        let mut whole=Vec::new();
        let full=self.build_catalog_tree(graph,key,&items,next_inode,|_,logical,plain|{
            let physical=*free.get(whole.len()).ok_or(Error::InvalidContext)?;
            whole.push((logical,*plain));
            Ok(RecordRef{physical,logical,generation,digest:[1;32]})
        },&BTreeSet::new());
        let mut part=Vec::new();
        let partial=self.build_partial_tree(graph,key,nodes,changes,next_inode,|_,logical,plain|{
            let physical=*free.get(part.len()).ok_or(Error::InvalidContext)?;
            part.push((logical,*plain));
            Ok(RecordRef{physical,logical,generation,digest:[1;32]})
        });
        // Neither fits in a volume that is this full.
        if whole.len()==free.len() && full.is_err() && partial.is_err(){return;}
        let ((tree,retained),(other,dropped))=(full.unwrap(),partial.unwrap());
        assert!(tree==other && whole==part,"{} {}",whole.len(),part.len());
        let gone:BTreeSet<u64>=graph.references().values().filter(|c|c.kind==block::Kind::Tree
            && !retained.contains(&c.record.physical)).map(|c|c.record.physical).collect();
        assert_eq!(gone,dropped);
    }
}
