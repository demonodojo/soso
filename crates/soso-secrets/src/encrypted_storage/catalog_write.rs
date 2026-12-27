//! Offline encrypted catalog transactions. This deliberately rebuilds the
//! entire metadata index and a single bitmap leaf; it is not a kernel
//! filesystem writer, an efficient incremental B+ update, or a DAC API.
use super::*;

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

fn branch_child(upper:Key,record:RecordRef)->encrypted_catalog::BranchChild{
    encrypted_catalog::BranchChild{upper,logical:record.logical,
        record:encrypted_catalog::DataRef{slot:record.physical,
            generation:record.generation,digest:record.digest}}
}

impl<D:BlockDevice> Storage<'_,D>{
    fn write_base(&mut self,authority:&mut impl RootAuthority,key:&DataKey,max_slots:u64)
        ->Result<VerifiedGraph,Error>
    {
        self.check()?;
        if self.root_staged || !self.staged.is_empty()
            || self.active.profile!=Profile::Catalog
            || self.active.geometry>encrypted_graph::BITS_PER_LEAF
        {return Err(Error::InvalidContext);}
        let graph=self.verify_current(key,max_slots)?;
        self.check_catalog(authority,&graph,key)?;
        Ok(graph)
    }

    fn collect_catalog_items(&mut self,graph:&VerifiedGraph,key:&DataKey)->Result<Vec<Item>,Error>{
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

    fn stage_tree_node(&mut self,authority:&mut impl RootAuthority,graph:&VerifiedGraph,
        key:&DataKey,slots:&mut impl Iterator<Item=u64>,logical:u64,plain:&[u8;BLOCK_SIZE])
        ->Result<RecordRef,Error>
    {
        let root=graph.root();
        self.stage(authority,graph,key,BlockContext{device:root.device,key_epoch:root.key_epoch,
            generation:root.generation.checked_add(1).ok_or(Error::InvalidContext)?,
            physical:slots.next().ok_or(Error::InvalidContext)?,owner:0,logical,kind:block::Kind::Tree},plain)
    }

    fn rebuild_catalog_tree(&mut self,authority:&mut impl RootAuthority,graph:&VerifiedGraph,
        key:&DataKey,items:&[Item],next_inode:u64,slots:&mut impl Iterator<Item=u64>)
        ->Result<RecordRef,Error>
    {
        let root=graph.root();
        let generation=root.generation.checked_add(1).ok_or(Error::InvalidContext)?;
        if items.len()<=encrypted_catalog::CAPACITY{
            let plain=zeroize::Zeroizing::new(encrypted_catalog::encode_root_leaf(
                items,root.geometry,generation,next_inode).map_err(|_|Error::InvalidEnvelope)?);
            return self.stage_tree_node(authority,graph,key,slots,0,&plain);
        }
        let mut logical=1u64;
        let mut children=Vec::new();
        for leaf in items.chunks(encrypted_catalog::CAPACITY){
            let plain=zeroize::Zeroizing::new(encrypted_catalog::encode_leaf(
                leaf,root.geometry,generation).map_err(|_|Error::InvalidEnvelope)?);
            let record=self.stage_tree_node(authority,graph,key,slots,logical,&plain)?;
            logical=logical.checked_add(1).ok_or(Error::InvalidContext)?;
            children.push(branch_child(leaf.last().ok_or(Error::InvalidContext)?.key,record));
        }
        let mut level=1u8;
        while children.len()>encrypted_catalog::ROOT_BRANCH_CAPACITY{
            let mut parents=Vec::new();
            for chunk in children.chunks(encrypted_catalog::BRANCH_CAPACITY){
                let plain=zeroize::Zeroizing::new(encrypted_catalog::encode_branch(
                    level,chunk,root.geometry,generation).map_err(|_|Error::InvalidEnvelope)?);
                let record=self.stage_tree_node(authority,graph,key,slots,logical,&plain)?;
                logical=logical.checked_add(1).ok_or(Error::InvalidContext)?;
                parents.push(branch_child(chunk.last().ok_or(Error::InvalidContext)?.upper,record));
            }
            children=parents;
            level=level.checked_add(1).ok_or(Error::InvalidContext)?;
            if level>32{return Err(Error::InvalidContext);}
        }
        let plain=zeroize::Zeroizing::new(encrypted_catalog::encode_root_branch(
            level,&children,root.geometry,generation,next_inode).map_err(|_|Error::InvalidEnvelope)?);
        self.stage_tree_node(authority,graph,key,slots,0,&plain)
    }

    /// The caller has updated the target inode and removed its old extent
    /// items. Preflight the complete tree, data and bitmap allocation,
    /// including the physical group cost, before staging any disk writes.
    fn commit_catalog_file(&mut self,authority:&mut impl RootAuthority,graph:&VerifiedGraph,
        key:&DataKey,mut items:Vec<Item>,ino:u64,content:&[u8],next_inode:u64,
        max_slots:u64,min_remaining_physical:u64)->Result<RootPin,Error>
    {
        let old=graph.root();
        let generation=old.generation.checked_add(1).ok_or(Error::InvalidContext)?;
        let data_count=content.len().div_ceil(BLOCK_SIZE);
        let item_count=items.len().checked_add(data_count).ok_or(Error::InvalidContext)?;
        let count=data_count.checked_add(tree_nodes(item_count)?)
            .and_then(|n|n.checked_add(1)).ok_or(Error::InvalidContext)?;
        let plan=self.plan_free_records(authority,graph,count,min_remaining_physical)?;
        items.try_reserve_exact(data_count).map_err(|_|Error::InvalidContext)?;
        // Use temporary nonzero digests solely to validate the namespace
        // and exact planned addresses before any writes. Each is replaced
        // with the actual authenticated digest before encoding the tree.
        for (index,&slot) in plan.slots[..data_count].iter().enumerate(){
            let offset=(index as u64).checked_mul(BLOCK_SIZE as u64).ok_or(Error::InvalidContext)?;
            items.push(Item{key:Key{inode:ino,kind:layout::KIND_EXTENT,offset},
                value:Value::Extent(encrypted_catalog::DataRef{slot,generation,digest:[1;32]})});
        }
        items.sort_by_key(|i|i.key);
        encrypted_catalog::validate_namespace(&items,old.geometry,generation,next_inode)
            .map_err(|_|Error::InvalidEnvelope)?;
        let mut bits=alloc::vec![0u8;old.geometry.div_ceil(8) as usize];
        bits[0]=3;
        for item in &items{
            if let Value::Extent(r)=&item.value{
                bits[(r.slot/8) as usize]|=1u8<<(r.slot%8);
            }
        }
        for &slot in &plan.slots{bits[(slot/8) as usize]|=1u8<<(slot%8);}
        let bitmap_plain=encrypted_graph::encode_bitmap_leaf(0,old.geometry,&bits)?;

        for (index,chunk) in content.chunks(BLOCK_SIZE).enumerate(){
            let slot=plan.slots[index];
            let mut plain=zeroize::Zeroizing::new([0;BLOCK_SIZE]);
            plain[..chunk.len()].copy_from_slice(chunk);
            let logical=index as u64;
            let record=self.stage(authority,graph,key,BlockContext{device:old.device,key_epoch:old.key_epoch,
                generation,physical:slot,owner:ino,logical,kind:block::Kind::Data},&plain)?;
            let k=Key{inode:ino,kind:layout::KIND_EXTENT,offset:logical*BLOCK_SIZE as u64};
            let index=items.binary_search_by_key(&k,|i|i.key).map_err(|_|Error::InvalidEnvelope)?;
            items[index].value=Value::Extent(encrypted_catalog::DataRef{
                slot:record.physical,generation:record.generation,digest:record.digest});
        }
        let mut slots=plan.slots.iter().copied().skip(data_count);
        let tree=self.rebuild_catalog_tree(authority,graph,key,&items,next_inode,&mut slots)?;
        let bitmap=self.stage(authority,graph,key,BlockContext{device:old.device,key_epoch:old.key_epoch,
            generation,physical:slots.next().ok_or(Error::InvalidContext)?,owner:0,logical:0,
            kind:block::Kind::Bitmap},&bitmap_plain)?;
        if slots.next().is_some(){return Err(Error::InvalidContext);}
        let pin=self.active_pin;
        let next=RootCommitment{generation,previous:pin.digest,tree,bitmap,..old};
        self.publish(authority,key,graph,pin,next,max_slots)
    }

    /// Privileged offline creation of a regular file. This is intentionally
    /// not an unprivileged path/DAC interface. The supplied floor protects
    /// this transaction's physical capacity, not a persistent volume quota.
    pub fn create_catalog_file(&mut self,authority:&mut impl RootAuthority,key:&DataKey,
        parent:u64,name:&str,permissions:layout::InodePermissions,mtime:u64,content:&[u8],
        max_slots:u64,min_remaining_physical:u64)->Result<(u64,RootPin),Error>
    {
        let result=(||{
            if name.is_empty() || name.len()>layout::NAME_MAX || name=="." || name==".."
                || name.as_bytes().contains(&0) || name.as_bytes().contains(&b'/')
            {return Err(Error::InvalidContext);}
            let graph=self.write_base(authority,key,max_slots)?;
            let ino=graph.next_inode().ok_or(Error::Authentication)?;
            let next_inode=ino.checked_add(1).ok_or(Error::InvalidContext)?;
            let mut items=self.collect_catalog_items(&graph,key)?;
            let parent_index=items.binary_search_by_key(&Key::inode(parent),|i|i.key)
                .map_err(|_|Error::InvalidContext)?;
            if !matches!(&items[parent_index].value,Value::Inode{file_type:layout::FT_DIR,..}){
                return Err(Error::InvalidContext);
            }
            if items.iter().any(|i|i.key.inode==parent &&
                matches!(&i.value,Value::Dirent{name:n,..} if n.as_slice()==name.as_bytes()))
            {return Err(Error::InvalidContext);}
            let mut offset=layout::name_hash(name.as_bytes());
            while items.binary_search_by_key(&Key{inode:parent,kind:layout::KIND_DIRENT,offset},|i|i.key).is_ok(){
                offset=offset.wrapping_add(1);
            }
            items.try_reserve(2).map_err(|_|Error::InvalidContext)?;
            items.push(Item{key:Key{inode:parent,kind:layout::KIND_DIRENT,offset},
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
