//! Changes that a mounted root has accepted and not published yet.
//!
//! They are kept in memory over the verified graph, and every read of the
//! mount sees them. One transaction then publishes all of them, so a cut
//! leaves the volume before or after the whole group, never with a part.
//!
//! A change is only accepted here when the group is sure to fit in the
//! volume, counting every record it could need in the worst case. Otherwise
//! the caller publishes first and the change goes in its own transaction,
//! which is the one that tells whether there is room.
use super::*;
use super::partial::{Change,Opened};
use super::root_write::Edit;
use alloc::boxed::Box;

/// Above this the group is published before taking more.
const MAX_BLOCKS:usize=64;
const MAX_CHANGES:usize=256;
/// Tree nodes kept in memory to plan the next changes of the group.
const MAX_NODES:usize=256;

#[derive(Default)]
pub(in crate::encrypted_storage) struct Group{
    /// By key, from what the disk holds to what it must hold. An extent
    /// whose block is in `blocks` has no new value until it is published.
    changes:BTreeMap<Key,Change>,
    /// Whole new contents of the data blocks.
    blocks:BTreeMap<Key,Box<zeroize::Zeroizing<[u8;BLOCK_SIZE]>>>,
    next_inode:Option<u64>,
    /// Some change may need space. Without one the group may use the reserve
    /// that lets files go when the volume is full.
    grows:bool,
    pub(super) nodes:Opened,
    room:Option<Room>,
}

/// What a group may use. The graph does not change while it grows.
#[derive(Clone,Copy)]
struct Room{blocks:u64,reserve:u64,tree:usize,levels:usize,bitmap:usize}
impl Room{
    /// The records needed in the worst case to change `keys` items, of which
    /// `new` did not exist, `data` of them with a block of their own.
    fn records(&self,keys:usize,new:usize,data:usize)->usize{
        // The path to each item, without counting a node twice.
        let path=(keys.max(1)*(self.levels+1)).min(self.tree);
        // Leaves that split, and a split may repeat in each level above.
        let split=if new==0{0}else{
            let leaves=new.min(keys.min(self.tree)+new.div_ceil(encrypted_catalog::CAPACITY));
            // And new levels on top when the root overflows.
            leaves*self.levels.max(1)+4+leaves/16
        };
        data+path+split+self.bitmap
    }
}

impl Group{
    pub(in crate::encrypted_storage) fn next_inode(&self)->Option<u64>{self.next_inode}
    /// Nothing to publish over this graph.
    pub(in crate::encrypted_storage) fn is_empty(&self,graph:&VerifiedGraph)->bool{
        self.changes.is_empty() && self.blocks.is_empty()
            && (self.next_inode.is_none() || self.next_inode==graph.next_inode())
    }
    /// The value of an item, if the group changes it.
    pub(in crate::encrypted_storage) fn value(&self,key:&Key)->Option<Option<&Value>>{
        self.changes.get(key).map(|c|c.new.as_ref())
    }
    pub(in crate::encrypted_storage) fn block(&self,key:&Key)->Option<&[u8;BLOCK_SIZE]>{
        self.blocks.get(key).map(|b|&***b)
    }
    /// New values between two keys, both included.
    pub(in crate::encrypted_storage) fn values(&self,lower:Key,upper:Key)->impl Iterator<Item=&Value>{
        self.changes.range(lower..=upper).filter_map(|(_,c)|c.new.as_ref())
    }
    /// The whole catalog with the group applied, except the new extents.
    pub(in crate::encrypted_storage) fn over(&self,items:Vec<Item>)->Result<Vec<Item>,Error>{
        partial::merge(items,&self.sorted())
    }
    fn sorted(&self)->Vec<Change>{self.changes.values().cloned().collect()}
    /// Put the group on top of the items just read between two keys.
    pub(super) fn cover(&self,lower:Key,upper:Key,found:&mut BTreeMap<Key,Value>){
        for (key,change) in self.changes.range(lower..=upper){
            match &change.new{
                Some(value)=>{found.insert(*key,value.clone());},
                None=>{found.remove(key);},
            }
        }
    }
    fn record(&mut self,step:Change)->Result<(),Error>{
        if step.key.kind==layout::KIND_INODE && step.new.is_none(){
            self.blocks.retain(|k,_|k.inode!=step.key.inode);
        }
        let old=match self.changes.remove(&step.key){
            Some(c)=>{
                if c.new!=step.old{return Err(Error::InvalidEnvelope);}
                c.old
            },
            None=>step.old,
        };
        if old!=step.new{self.changes.insert(step.key,Change{key:step.key,old,new:step.new});}
        Ok(())
    }
}

impl<D:BlockDevice> Storage<'_,D>{
    fn room(&mut self,authority:&mut impl RootAuthority,graph:&VerifiedGraph,key:&DataKey,nodes:&mut Opened)
        ->Result<Room,Error>
    {
        let floor=authority.physical_floor(self.active,self.geometry.physical_blocks())?;
        let levels=match self.read_node(graph,key,nodes,graph.root().tree,true)?.0{
            Node::Leaf(_)=>0,
            Node::Branch{level,..}=>usize::from(level),
        };
        Ok(Room{blocks:self.geometry.capacity(graph)?.allocatable_physical_blocks.saturating_sub(floor),
            reserve:self.removal_reserve(graph)?,
            tree:graph.references().values().filter(|c|c.kind==block::Kind::Tree).count(),levels,
            bitmap:bitmap_tree::node_count(self.geometry.slots())?})
    }

    /// Records in all, and those that new content could still take, without
    /// what is kept for the volume and for removals.
    pub(in crate::encrypted_storage) fn content_space(&self,authority:&mut impl RootAuthority,
        graph:&VerifiedGraph,group:&Group)->Result<(u64,u64),Error>{
        let kept=authority.physical_floor(self.active,self.geometry.physical_blocks())?
            .checked_add(self.removal_reserve(graph)?).ok_or(Error::InvalidContext)?;
        let blocks=self.geometry.capacity(graph)?.allocatable_physical_blocks.saturating_sub(kept);
        let records=match self.geometry.layout(){
            Layout::Pairs=>blocks/2,
            Layout::Packed=>blocks/GROUP_BLOCKS*RECORDS_PER_GROUP,
        };
        Ok((self.geometry.record_capacity(),records.saturating_sub(group.blocks.len() as u64)))
    }

    /// Take one change into the group. `false`: it was left out, because the
    /// group is full or might not fit in the volume with it.
    pub(in crate::encrypted_storage) fn gather(&mut self,authority:&mut impl RootAuthority,
        graph:&VerifiedGraph,key:&DataKey,group:&mut Group,edit:Edit<'_>,now:u64)
        ->Result<bool,read_view::ViewError>
    {
        let result=self.gather_inner(authority,graph,key,group,edit,now);
        if matches!(&result,Err(read_view::ViewError::Storage(_))){self.fenced=true;}
        result
    }

    fn gather_inner(&mut self,authority:&mut impl RootAuthority,
        graph:&VerifiedGraph,key:&DataKey,group:&mut Group,edit:Edit<'_>,now:u64)
        ->Result<bool,read_view::ViewError>
    {
        // Nothing is published here, so the authority is not asked again.
        if graph.root()!=self.active || !key.matches_root(self.active) || self.root_staged
            || !self.staged.is_empty() || !self.sidecars.is_empty(){return Err(Error::Authentication.into());}
        self.check()?;
        let room=match group.room{
            Some(room)=>room,
            None=>{
                let room=self.room(authority,graph,key,&mut group.nodes)?;
                group.room=Some(room);room
            },
        };
        let step=self.prepare_edit(graph,key,group,edit,now)?;
        if group.nodes.len()>MAX_NODES{group.nodes=Opened::default();}
        let data=group.blocks.len()+step.updates.iter().filter(|u|!group.blocks.contains_key(&u.key)).count();
        // An item changed twice counts twice, which only publishes earlier.
        let changes=group.changes.len()+step.changes.len();
        if data>MAX_BLOCKS || changes>MAX_CHANGES{return Ok(false);}
        let new=data+group.changes.values().chain(&step.changes).filter(|c|c.old.is_none()).count();
        let records=room.records(changes+data,new,data) as u64;
        let grows=group.grows || !step.frees;
        let blocks=if grows{room.blocks.saturating_sub(room.reserve)}else{room.blocks};
        if !self.geometry.physical_cost(records).is_ok_and(|cost|cost<=blocks){return Ok(false);}

        for change in step.changes{group.record(change)?;}
        if let Edit::Resize{ino,size}=edit{
            group.blocks.retain(|k,_|k.inode!=ino || k.offset<size);
            let within=(size%BLOCK_SIZE as u64) as usize;
            let last=Key{inode:ino,kind:layout::KIND_EXTENT,offset:size-within as u64};
            if let Some(block)=group.blocks.get_mut(&last){block[within..].fill(0);}
        }
        for update in step.updates{
            let DataInput::Patch{old,within,bytes}=update.input else{return Err(Error::InvalidContext.into());};
            let end=within.checked_add(bytes.len()).filter(|&end|end<=BLOCK_SIZE).ok_or(Error::InvalidContext)?;
            if !group.blocks.contains_key(&update.key){
                let plain=match old{
                    Some(child)=>self.open_verified_record(graph,key,child)?,
                    None=>zeroize::Zeroizing::new([0;BLOCK_SIZE]),
                };
                group.blocks.insert(update.key,Box::new(plain));
            }
            let block=group.blocks.get_mut(&update.key).ok_or(Error::Authentication)?;
            block[within..end].copy_from_slice(bytes);
        }
        group.next_inode=Some(step.next);
        group.grows=grows;
        Ok(true)
    }

    /// Publish the group in one transaction and return the new graph, or
    /// `None` if there was nothing to do. If the device has no room for it
    /// the group stays as it was and nothing was written.
    pub(in crate::encrypted_storage) fn publish_group(&mut self,authority:&mut impl RootAuthority,
        graph:&VerifiedGraph,key:&DataKey,group:&mut Group,max_slots:u64)
        ->Result<Option<VerifiedGraph>,read_view::ViewError>
    {
        self.check()?;
        if group.is_empty(graph){*group=Group::default();return Ok(None);}
        let result=self.publish_group_inner(authority,graph,key,group,max_slots);
        if matches!(&result,Err(read_view::ViewError::Storage(_))){self.fenced=true;}
        let new=result?;
        *group=Group::default();
        Ok(Some(new))
    }

    fn publish_group_inner(&mut self,authority:&mut impl RootAuthority,
        graph:&VerifiedGraph,key:&DataKey,group:&mut Group,max_slots:u64)
        ->Result<VerifiedGraph,read_view::ViewError>
    {
        self.check_catalog(authority,graph,key)?;
        let nodes=core::mem::take(&mut group.nodes);
        let next=group.next_inode.or(graph.next_inode()).ok_or(Error::Authentication)?;
        let updates:Vec<DataUpdate<'_>>=group.blocks.iter()
            .map(|(key,block)|DataUpdate{key:*key,input:DataInput::Bytes(&block[..])}).collect();
        self.publish_changes(authority,graph,key,nodes,group.sorted(),&updates,next,!group.grows,max_slots)
    }
}
