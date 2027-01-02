//! Same-format primary publication. Never expose a mutable raw metadata
//! handle. The complete candidate and every new physical block are
//! admitted before the first write; old reachable pages remain excluded.
use super::*;
use super::super::super::extent_index::{Entry,Key};

struct Overlay<'a,D,A>{
    dev:&'a mut D,authority:&'a A,old:&'a Allocator,next:&'a Allocator,
    headroom:u64,staged:Vec<(u64,Block)>,reserved:Vec<u64>,
}
impl<D:BlockDevice,A:PrimaryAuthority> PageStore for Overlay<'_,D,A>{
    fn block_count(&self)->u64{self.old.total}
    fn read_fresh(&mut self,address:u64,out:&mut Block)->Result<(),CommitError>{
        if let Ok(i)=self.staged.binary_search_by_key(&address,|p|p.0){
            *out=self.staged[i].1;return Ok(());
        }
        fresh(self.dev,address,out)
    }
    fn reserve_new(&mut self,pages:u64)->Result<(),CommitError>{
        if !self.reserved.is_empty(){return Err(CommitError::Conflict);}
        if pages==0{return Ok(());}
        let total=pages.checked_add(self.staged.len() as u64).ok_or(CommitError::Geometry)?;
        // Both maps must consider the staging addresses free. The old
        // map includes ALL selected metadata, including pages that the
        // next root will no longer reference. No overwrite of payload.
        let runs=joint_runs(self.old,self.next,total,self.headroom)?;
        let count=usize::try_from(pages).map_err(|_|ImageError::TooLarge)?;
        self.staged.try_reserve(count).map_err(|_|ImageError::TooLarge)?;
        let mut selected=Vec::new();selected.try_reserve_exact(count).map_err(|_|ImageError::TooLarge)?;
        'outer:for run in runs{
            for physical in run.physical..run.physical+run.blocks{
                let address=physical-self.old.start;
                if self.staged.binary_search_by_key(&address,|p|p.0).is_err(){
                    selected.push(address);
                    if selected.len()==count{break 'outer;}
                }
            }
        }
        if selected.len()!=count{return Err(CommitError::Corrupt);}
        selected.reverse();self.reserved=selected;Ok(())
    }
    fn stage_new(&mut self,page:&Block)->Result<u64,CommitError>{
        let address=self.reserved.pop().ok_or(CommitError::Conflict)?;
        let i=self.staged.binary_search_by_key(&address,|p|p.0).err().ok_or(CommitError::Corrupt)?;
        self.staged.insert(i,(address,*page));Ok(address)
    }
    fn sha256(&self,page:&Block)->[u8;32]{self.authority.sha256(page)}
}
impl<D:BlockDevice,A:PrimaryAuthority> Overlay<'_,D,A>{
    fn prune(&mut self,root:Option<PageRef>)->Result<(),CommitError>{
        if !self.reserved.is_empty(){return Err(CommitError::Corrupt);}
        let live=extent_index::staged_reachable(root,&self.staged,|p|self.authority.sha256(p))?;
        self.staged.retain(|p|live.contains(&p.0));Ok(())
    }
}
fn same_volume(a:&Volume,b:&Volume)->bool{
    a.capacity==b.capacity && a.policy==b.policy && a.used==b.used &&
        a.registry==b.registry && a.encrypted==b.encrypted && a.extents==b.extents
}
fn same_descriptor(a:&Volume,b:&Volume)->bool{
    a.capacity==b.capacity && a.policy==b.policy &&
        a.registry==b.registry && a.encrypted==b.encrypted
}
fn same_payload(expected:&Allocator,actual:&Allocator,id:VolumeId)->bool{
    expected.start==actual.start && expected.total==actual.total &&
        expected.volumes.len().checked_add(1)==Some(actual.volumes.len()) &&
        expected.volumes.iter().all(|(key,v)|*key!=id &&
            actual.volumes.get(key).is_some_and(|w|same_volume(v,w)))
}
fn ordinary_candidate(old:&Allocator,next:&Allocator,id:VolumeId)->Result<(),CommitError>{
    // Metadata and classified incarnations are inaccessible to the
    // ordinary interface, even if a public Snapshot was edited.
    for (&key,v) in &old.volumes{
        if key==id || v.registry.is_some() || v.encrypted.is_some(){
            if !next.volumes.get(&key).is_some_and(|w|same_volume(v,w)){
                return Err(CommitError::RetainedExtent);
            }
        }
    }
    for (&key,v) in &next.volumes{
        if v.registry.is_some() || v.encrypted.is_some(){
            if !old.volumes.get(&key).is_some_and(|w|same_volume(v,w)){
                return Err(CommitError::InvalidDataWrite);
            }
        }
    }
    validate_transition(old,next)
}

// Ordered streaming diff: no second complete vector of extents. Only
// changed keys are copied. At most the current candidate's new pages
// survive between edits; abandoned RAM-only copies can be reused.
fn edit_tree<D:BlockDevice,A:PrimaryAuthority>(store:&mut Overlay<'_,D,A>,root:Option<PageRef>,
    old:&Allocator,next:&Allocator,metadata:VolumeId)->Result<Option<PageRef>,CommitError>{
    let mut left=extent_index::allocator_entries(old).filter(|e|e.key.volume!=metadata).peekable();
    let mut right=extent_index::allocator_entries(next).peekable();
    let mut root=root;
    loop{
        let change:Option<(Key,Option<Entry>,Option<Entry>)>=match (left.peek().copied(),right.peek().copied()){
            (Some(a),Some(b)) if a.key==b.key=>{
                left.next();right.next();if a==b{continue;}
                Some((a.key,Some(b),Some(a)))
            },
            (Some(a),Some(b)) if a.key<b.key=>{left.next();Some((a.key,None,Some(a)))},
            (Some(a),None)=>{left.next();Some((a.key,None,Some(a)))},
            (_,Some(b))=>{right.next();Some((b.key,Some(b),None))},
            (None,None)=>None,
        };
        let Some((key,value,prior))=change else{break;};
        let (updated,actual)=extent_index::edit(store,root,key,value)?;
        if actual!=prior{return Err(CommitError::Corrupt);}
        root=updated;store.prune(root)?;
    }
    Ok(root)
}

// Policy-only changes share the unchanged authenticated tail. A change
// near the beginning need not rewrite any following descriptor page.
// The old chain is freshly authenticated before following any locator.
fn policies<D:BlockDevice,A:PrimaryAuthority>(store:&mut Overlay<'_,D,A>,
    old:PrimaryPin,next:&mut PrimaryPin,a:&Allocator)->Result<(),CommitError>{
    if old.volumes==next.volumes && a.volumes.iter().all(|(id,v)|
        store.old.volumes.get(id).is_some_and(|w|same_descriptor(v,w))){
        return Ok(());
    }
    let mut previous=Vec::new();let mut address=old.policy_address;let mut digest=old.policy_digest;
    let count=old.volumes.div_ceil(PER_PAGE as u64).max(1);
    previous.try_reserve_exact(usize::try_from(count).map_err(|_|ImageError::TooLarge)?)
        .map_err(|_|ImageError::TooLarge)?;
    for _ in 0..count{
        let mut page=[0;BLOCK_SIZE];store.read_fresh(address,&mut page)?;
        if store.sha256(&page)!=digest{return Err(CommitError::Corrupt);}
        policy_format(&page)?;
        previous.push((address,digest));
        address=n(&page,8);digest=page[16..48].try_into().unwrap();
    }
    if address!=0 || digest!=[0;32]{return Err(CommitError::Corrupt);}
    let mut records=a.volumes.iter().rev();
    let pages=a.volumes.len().div_ceil(PER_PAGE).max(1);
    let mut tail=0;let mut hash=[0;32];
    for i in (0..pages).rev(){
        let len=(a.volumes.len()-i*PER_PAGE).min(PER_PAGE);
        let mut page=[0;BLOCK_SIZE];page[..8].copy_from_slice(POLICY_MAGIC);
        put(&mut page,8,tail);page[16..48].copy_from_slice(&hash);put(&mut page,48,len as u64);
        for j in (0..len).rev(){
            let (&id,v)=records.next().ok_or(CommitError::Corrupt)?;
            let at=POLICY_HEADER+j*RECORD_BYTES;
            if v.encrypted.is_some_and(|t|t.role==crate::EncryptedRole::Retention){
                page[..8].copy_from_slice(ROLE_POLICY_MAGIC);
            }
            page[at..at+RECORD_BYTES].copy_from_slice(&Descriptor::from_volume(id,v).encode(next)?);
        }
        hash=store.sha256(&page);
        if hash==[0;32]{return Err(CommitError::Corrupt);}
        if let Some(&(address,prior))=previous.get(i){
            if hash==prior{tail=address;continue;}
        }
        store.reserve_new(1)?;tail=store.stage_new(&page)?;
    }
    if records.next().is_some(){return Err(CommitError::Corrupt);}
    next.policy_address=tail;next.policy_digest=hash;Ok(())
}
pub(super) fn successor_plan<D:BlockDevice,A:PrimaryAuthority>(dev:&mut D,authority:&A,
    old_pin:PrimaryPin,old:&Allocator,mut candidate:Allocator,lender:Option<VolumeId>)
    ->Result<Plan,CommitError>{
    let headroom=metadata_headroom(old,&candidate,lender)?;
    candidate.remove_registry(old_pin.metadata_volume).map_err(CommitError::Allocation)?;
    let mut next=PrimaryPin{generation:old_pin.generation.checked_add(1).ok_or(CommitError::GenerationOverflow)?,
        volumes:candidate.volumes.len() as u64,..old_pin};
    let mut store=Overlay{dev,authority,old,next:&candidate,headroom,staged:Vec::new(),reserved:Vec::new()};
    next.extents=match edit_tree(&mut store,old_pin.extents,old,&candidate,old_pin.metadata_volume){
        Ok(root)=>root,
        Err(CommitError::Allocation(crate::Error::NoSpace|crate::Error::ReservedSpace))=>{
            // A dense compaction may fit where repeated path copies do
            // not. No I/O has occurred. Never fallback on corruption,
            // a failed read, an invalid transition or an ambiguous CAS.
            store.staged.clear();store.reserved.clear();
            extent_index::build_from_allocator(&mut store,&candidate)?
        },
        Err(e)=>return Err(e),
    };
    policies(&mut store,old_pin,&mut next,&candidate)?;
    old_pin.successor(next)?;
    if !store.reserved.is_empty(){return Err(CommitError::Corrupt);}
    // Full fresh validation of all retained and staged pages, including
    // disjoint payload/metadata and successor guarantees, before writes.
    let actual=reconstruct(&mut store,next)?;
    if !same_payload(&candidate,&actual,next.metadata_volume){return Err(CommitError::Corrupt);}
    Ok(Plan{pin:next,pages:store.staged,candidate:actual})
}

/// One successor map for a whole admitted sequence. Its payload goes
/// straight to blocks that the selected map considers free, each written
/// once, so an unfinished sequence changes nothing that is selected.
pub(super) struct Joint{
    /// Batches still to be written, the next one last.
    pub(super) pending:Vec<Vec<u64>>,
    pub(super) prior:PrimaryPin,pub(super) plan:Plan,
    /// Physical block and digest of what has been written, by address.
    pub(super) staged:Vec<(u64,[u8;32])>,
}

impl<D:BlockDevice,A:PrimaryAuthority> Primary<D,A>{
    /// Write the next batch of a joint sequence. Nothing is selected.
    pub(super) fn stage_batch(&mut self,joint:&mut Joint,id:VolumeId,writes:&[(u64,&Block)])
        ->Result<(),CommitError>{
        let pin=self.pin()?;
        let batch=joint.pending.last().ok_or(CommitError::Conflict)?;
        if pin!=joint.prior || !batch.iter().copied().eq(writes.iter().map(|(n,_)|*n)){
            return Err(CommitError::Conflict);
        }
        joint.staged.try_reserve(writes.len()).map_err(|_|ImageError::TooLarge)?;
        self.fenced=true;
        for &(logical,data) in writes{
            let p=is_new_block(&self.active,&joint.plan.candidate,id,logical)?;
            let at=joint.staged.binary_search_by_key(&p,|s|s.0).err().ok_or(CommitError::Conflict)?;
            self.dev.write_block(p-pin.start,data).map_err(|_|CommitError::Io)?;
            self.dev.invalidate_block(p-pin.start);
            joint.staged.insert(at,(p,self.authority.sha256(data)));
        }
        joint.pending.pop();self.fenced=false;Ok(())
    }
    /// Read as the sequence will leave the volume: what it has already
    /// written, and the selected contents for everything else.
    pub(super) fn read_staged(&mut self,joint:&Joint,id:VolumeId,logical:u64,out:&mut Block)
        ->Result<(),CommitError>{
        out.fill(0);let pin=self.pin()?;
        if pin!=joint.prior{return Err(CommitError::Conflict);}
        let next=joint.plan.candidate.translate(id,logical).map_err(CommitError::Allocation)?;
        if let Some(p)=next.filter(|p|joint.staged.binary_search_by_key(p,|s|s.0).is_ok()){
            if let Err(e)=fresh(&mut self.dev,p-pin.start,out){self.fenced=true;return Err(e);}
            return Ok(());
        }
        self.read_inner(id,logical,out)
    }
    /// Select the whole sequence with a single advance of the authority.
    pub(super) fn publish_joint(&mut self,joint:Joint)->Result<PrimaryPin,CommitError>{
        let Joint{pending,prior,plan:Plan{pin,pages,candidate},staged}=joint;
        if !pending.is_empty() || self.pin()?!=prior{return Err(CommitError::Conflict);}
        self.fenced=true;
        // Exactly the new payload blocks of the candidate were written.
        let mut count=0usize;
        for (&id,v) in &candidate.volumes{
            if id==pin.metadata_volume{continue;}
            for &e in v.extents.values(){
                if unchanged(&self.active,id,e){continue;}
                for p in e.physical..e.physical+e.blocks{
                    if staged.binary_search_by_key(&p,|s|s.0).is_err(){return Err(CommitError::Corrupt);}
                    count+=1;
                }
            }
        }
        if count!=staged.len(){return Err(CommitError::Corrupt);}
        if self.authority.current_primary()?!=prior{return Err(CommitError::Conflict);}
        for (address,page) in pages{
            self.dev.write_block(address,&page).map_err(|_|CommitError::Io)?;
            self.dev.invalidate_block(address);
        }
        self.dev.flush().map_err(|_|CommitError::Io)?;
        let mut actual=[0;BLOCK_SIZE];
        for &(p,digest) in &staged{
            fresh(&mut self.dev,p-pin.start,&mut actual)?;
            if self.authority.sha256(&actual)!=digest{return Err(CommitError::Corrupt);}
        }
        self.select(prior,pin,candidate)
    }
    // Everything the candidate needs is durable and has been read back.
    // The session stays fenced unless the authority confirms it.
    fn select(&mut self,expected:PrimaryPin,pin:PrimaryPin,candidate:Allocator)->Result<PrimaryPin,CommitError>{
        self.fenced=true;
        let rebuilt=reconstruct(&mut DiskPages{dev:&mut self.dev,authority:&self.authority},pin)?;
        if !same_map(&rebuilt,&candidate) || self.authority.current_primary()?!=expected{
            return Err(CommitError::Corrupt);
        }
        self.authority.advance_primary(expected,pin)?;
        if self.authority.current_primary()?!=pin{return Err(CommitError::Conflict);}
        self.active=candidate;self.pin=pin;self.fenced=false;Ok(pin)
    }
    /// Read only ordinary volume data. Classified and metadata access
    /// stays unavailable through the ordinary interface.
    pub fn read(&mut self,id:VolumeId,logical:u64,out:&mut Block)->Result<(),CommitError>{
        out.fill(0);self.pin()?;
        let v=self.active.volumes.get(&id).ok_or(CommitError::InvalidDataWrite)?;
        if v.registry.is_some() || v.encrypted.is_some(){return Err(CommitError::InvalidDataWrite);}
        self.read_inner(id,logical,out)
    }
    pub(super) fn read_inner(&mut self,id:VolumeId,logical:u64,out:&mut Block)->Result<(),CommitError>{
        out.fill(0);let pin=self.pin()?;
        if id==pin.metadata_volume{return Err(CommitError::InvalidDataWrite);}
        if let Some(p)=self.active.translate(id,logical).map_err(CommitError::Allocation)?{
            if let Err(e)=fresh(&mut self.dev,p-pin.start,out){self.fenced=true;return Err(e);}
        }
        Ok(())
    }
    /// Ordinary volume publication. The caller must pass the exact
    /// selected pin and an allocator retaining all classified volumes.
    /// No generic mutation or deletion of classified incarnations.
    pub fn publish(&mut self,expected:PrimaryPin,candidate:Allocator,writes:&[NewBlock<'_>])
        ->Result<PrimaryPin,CommitError>{
        if self.pin()?!=expected{return Err(CommitError::StaleGeneration);}
        ordinary_candidate(&self.active,&candidate,expected.metadata_volume)?;
        for w in writes{
            let v=candidate.volumes.get(&w.volume).ok_or(CommitError::InvalidDataWrite)?;
            if v.registry.is_some() || v.encrypted.is_some(){return Err(CommitError::InvalidDataWrite);}
        }
        self.publish_inner(expected,candidate,writes,None,None)
    }
    pub(super) fn publish_inner(&mut self,expected:PrimaryPin,candidate:Allocator,writes:&[NewBlock<'_>],
        lender:Option<VolumeId>,admitted:Option<PrimaryPin>)->Result<PrimaryPin,CommitError>{
        if self.pin()?!=expected{return Err(CommitError::StaleGeneration);}
        validate_transition(&self.active,&candidate)?;
        if let Some(id)=lender{
            if self.active.volumes.get(&id).and_then(|v|v.encrypted).is_none(){
                return Err(CommitError::InvalidDataWrite);
            }
        }
        if !candidate.volumes.get(&expected.metadata_volume).zip(self.active.volumes.get(&expected.metadata_volume))
            .is_some_and(|(a,b)|same_volume(a,b)){return Err(CommitError::RetainedExtent);}
        let mut by_physical=BTreeMap::new();
        for w in writes{
            if w.volume==expected.metadata_volume{return Err(CommitError::InvalidDataWrite);}
            let p=is_new_block(&self.active,&candidate,w.volume,w.logical)?;
            if by_physical.insert(p,w.data).is_some(){return Err(CommitError::InvalidDataWrite);}
        }
        self.audit()?;
        let plan=successor_plan(&mut self.dev,&self.authority,expected,&self.active,candidate,lender);
        let Plan{pin,pages,candidate}=match plan{
            Ok(v)=>v,
            Err(e @ (CommitError::Allocation(crate::Error::NoSpace|crate::Error::ReservedSpace)|
                CommitError::Image(ImageError::TooLarge)))=>return Err(e),
            Err(e)=>{self.fenced=true;return Err(e);}
        };
        if admitted.is_some_and(|p|p!=pin){self.fenced=true;return Err(CommitError::Conflict);}
        self.fenced=true;
        if self.authority.current_primary()?!=expected{return Err(CommitError::Conflict);}
        let zero=[0;BLOCK_SIZE];let mut actual=[0;BLOCK_SIZE];
        // New data are initialized before the selector can reference
        // them, including holes with no explicit NewBlock supplied.
        for (&id,v) in &candidate.volumes{
            if id==pin.metadata_volume{continue;}
            for &e in v.extents.values(){
                if unchanged(&self.active,id,e){continue;}
                for p in e.physical..e.physical+e.blocks{
                    let n=p-pin.start;
                    self.dev.write_block(n,by_physical.get(&p).copied().unwrap_or(&zero)).map_err(|_|CommitError::Io)?;
                    self.dev.invalidate_block(n);
                }
            }
        }
        for (address,page) in pages{
            self.dev.write_block(address,&page).map_err(|_|CommitError::Io)?;
            self.dev.invalidate_block(address);
        }
        self.dev.flush().map_err(|_|CommitError::Io)?;
        for (&id,v) in &candidate.volumes{
            if id==pin.metadata_volume{continue;}
            for &e in v.extents.values(){
                if unchanged(&self.active,id,e){continue;}
                for p in e.physical..e.physical+e.blocks{
                    fresh(&mut self.dev,p-pin.start,&mut actual)?;
                    if &actual!=by_physical.get(&p).copied().unwrap_or(&zero){return Err(CommitError::Corrupt);}
                }
            }
        }
        self.select(expected,pin,candidate)
    }
}
