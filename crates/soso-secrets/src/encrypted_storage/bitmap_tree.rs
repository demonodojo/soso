//! Bottom-up bitmap construction over authenticated record slots.
//! Allocation is decided before any writes, including the bitmap's own
//! records. No circular allocation or reliance on uncommitted free space.
use super::*;

pub(super) fn node_count(geometry:u64)->Result<usize,Error>{
    if geometry<4{return Err(Error::InvalidContext);}
    let mut width=geometry.div_ceil(encrypted_graph::BITS_PER_LEAF);
    let mut total=width;
    let mut level=0;
    while width>1{
        width=width.div_ceil(encrypted_graph::MAX_CHILDREN as u64);
        total=total.checked_add(width).ok_or(Error::InvalidContext)?;
        level+=1;
        if level>32{return Err(Error::InvalidContext);}
    }
    usize::try_from(total).map_err(|_|Error::InvalidContext)
}

/// Emit canonical bitmap nodes, leaves first and root last. Logical
/// identities are unique and increasing per level; root identity is 0.
/// The final partially covered leaf has exactly its required bit length.
pub(super) fn build(geometry:u64,generation:u64,occupied:&BTreeSet<u64>,
    slots:&[u64],mut emit:impl FnMut(u64,u64,&[u8;BLOCK_SIZE])->Result<RecordRef,Error>)
    ->Result<RecordRef,Error>
{
    if generation==0 || slots.len()!=node_count(geometry)?
        || !occupied.contains(&0) || !occupied.contains(&1)
        || occupied.last().is_some_and(|&s|s>=geometry)
    {return Err(Error::InvalidContext);}
    let mut unique=BTreeSet::new();
    for &slot in slots{
        if slot<2 || !occupied.contains(&slot) || !unique.insert(slot){
            return Err(Error::InvalidContext);
        }
    }
    let mut slots=slots.iter().copied();
    let mut logical=1u64;
    let leaf_count=geometry.div_ceil(encrypted_graph::BITS_PER_LEAF);
    let mut children=Vec::new();
    children.try_reserve_exact(usize::try_from(leaf_count).map_err(|_|Error::InvalidContext)?)
        .map_err(|_|Error::InvalidContext)?;
    for index in 0..leaf_count{
        let start=index*encrypted_graph::BITS_PER_LEAF;
        let count=(geometry-start).min(encrypted_graph::BITS_PER_LEAF);
        let mut bits=[0u8; (encrypted_graph::BITS_PER_LEAF/8) as usize];
        for &slot in occupied.range(start..start+count){
            let bit=slot-start;
            bits[(bit/8) as usize]|=1u8<<(bit%8);
        }
        let plain=encrypted_graph::encode_bitmap_leaf(start,geometry,&bits[..count.div_ceil(8) as usize])?;
        let id=if leaf_count==1{0}else{logical};
        let slot=slots.next().ok_or(Error::InvalidContext)?;
        let record=emit(slot,id,&plain)?;
        if record.physical!=slot || record.logical!=id || record.generation!=generation
            || record.digest==[0;32]{return Err(Error::Authentication);}
        children.push(Child{kind:block::Kind::Bitmap,owner:0,record});
        logical=logical.checked_add(1).ok_or(Error::InvalidContext)?;
    }
    let mut level=1u8;
    while children.len()>1{
        let width=children.len().div_ceil(encrypted_graph::MAX_CHILDREN);
        let mut parents=Vec::new();
        parents.try_reserve_exact(width).map_err(|_|Error::InvalidContext)?;
        for chunk in children.chunks(encrypted_graph::MAX_CHILDREN){
            let plain=encrypted_graph::encode_node(block::Kind::Bitmap,level,chunk,geometry,generation)?;
            let id=if width==1{0}else{logical};
            let slot=slots.next().ok_or(Error::InvalidContext)?;
            let record=emit(slot,id,&plain)?;
            if record.physical!=slot || record.logical!=id || record.generation!=generation
                || record.digest==[0;32]{return Err(Error::Authentication);}
            parents.push(Child{kind:block::Kind::Bitmap,owner:0,record});
            logical=logical.checked_add(1).ok_or(Error::InvalidContext)?;
        }
        children=parents;
        level=level.checked_add(1).ok_or(Error::InvalidContext)?;
    }
    if slots.next().is_some(){return Err(Error::InvalidContext);}
    Ok(children.pop().ok_or(Error::InvalidContext)?.record)
}

#[cfg(test)]
mod tests{
    use super::*;
    #[test]
    fn bitmap_budget_and_exact_ranges_at_fanout_boundaries(){
        let leaf=encrypted_graph::BITS_PER_LEAF;
        let fan=encrypted_graph::MAX_CHILDREN as u64;
        for (geometry,nodes) in [(leaf,1),(leaf+1,3),(leaf*fan,fan+1),(leaf*fan+1,fan+4)]{
            assert_eq!(node_count(geometry).unwrap() as u64,nodes);
            let slots:Vec<_>=(2..2+nodes).collect();
            let occupied:BTreeSet<_>=(0..2+nodes).chain(core::iter::once(geometry-1)).collect();
            let mut emitted=0;
            let root=build(geometry,1,&occupied,&slots,|physical,logical,plain|{
                emitted+=1;
                if &plain[..8]==b"SOSOEA01"{
                    let start=u64::from_le_bytes(plain[8..16].try_into().unwrap());
                    let count=u64::from_le_bytes(plain[16..24].try_into().unwrap());
                    assert_eq!(count,(geometry-start).min(leaf));
                    if start+count==geometry{
                        assert_ne!(plain[32+((count-1)/8) as usize] & (1<<((count-1)%8)),0);
                    }
                }
                Ok(RecordRef{physical,logical,generation:1,digest:digest(plain)})
            }).unwrap();
            assert_eq!(emitted,nodes);
            assert_eq!(root.logical,0);
            assert_eq!(root.physical,*slots.last().unwrap());
        }
    }
}
