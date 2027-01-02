//! Read-only, permission-checked catalog session for a future VFS adapter.
//! No raw inode handles, write APIs, symlink following or kernel mount.
//! The caller owns an authenticated identity and the independent volume
//! lease for the complete session. All operations recheck the root pin.
use super::*;
use alloc::string::String;
use sosofs::permissions::{self,Access,Identity};

pub const MAX_PATH_BYTES:usize=4096;

pub mod namespace;
pub mod root;

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum ViewError{Denied,InvalidPath,NotFound,Whiteout,NotDirectory,NotFile,Symlink,Limit,
    Exists,NotEmpty,NoSpace,Storage(Error)}
impl From<Error> for ViewError{
    fn from(e:Error)->Self{Self::Storage(e)}
}
type Result<T>=core::result::Result<T,ViewError>;

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct Stat{
    pub file_type:u8,
    pub size:u64,
    pub mtime:u64,
    /// Names of a file.
    pub nlink:u32,
    pub permissions:layout::InodePermissions,
}

fn components(path:&str)->Result<impl Iterator<Item=&str>>{
    if !path.starts_with('/') || path.len()>MAX_PATH_BYTES || path.as_bytes().contains(&0){
        return Err(ViewError::InvalidPath);
    }
    let rest=&path[1..];
    if !rest.is_empty() && (rest.split('/').any(|p|p.is_empty() || p=="." || p==".." || p.len()>layout::NAME_MAX)){
        return Err(ViewError::InvalidPath);
    }
    Ok(rest.split('/').filter(|p|!p.is_empty()))
}

impl<D:BlockDevice> Storage<'_,D>{
    // Scan just the B+ key range of one directory. Bounds and ordering
    // have already been authenticated by verify_current. Every accessed
    // node is reauthenticated. No assumption about gaps in hash probing.
    fn visit_dirents(&mut self,graph:&VerifiedGraph,key:&DataKey,parent:u64,
        mut visit:impl FnMut(u64,&[u8])->Result<bool>)->Result<()>
    {
        let root=graph.root();
        let lower=Key{inode:parent,kind:layout::KIND_DIRENT,offset:0};
        let upper=Key{offset:u64::MAX,..lower};
        let mut pending=Vec::new();
        pending.push((root.tree,true));
        while let Some((r,is_root))=pending.pop(){
            let plain=self.open_verified_record(graph,key,Child{kind:block::Kind::Tree,owner:0,record:r})?;
            let (node,next)=encrypted_catalog::decode_node(&plain,root.geometry,r.generation,is_root)
                .map_err(|_|Error::InvalidEnvelope)?;
            if is_root && next!=graph.next_inode(){return Err(Error::Authentication.into());}
            match node{
                Node::Leaf(items)=>{
                    for item in items{
                        if item.key<lower || item.key>upper || self.group.value(&item.key).is_some(){continue;}
                        let (child,name)=match item.value{
                            Value::Dirent{child,name}=>(child,name),
                            Value::Whiteout{name}=>(0,name),
                            Value::OpaqueDirectory=>continue,
                            _=>return Err(Error::InvalidEnvelope.into()),
                        };
                        if !visit(child,&name)?{return Ok(());}
                    }
                },
                Node::Branch{children,..}=>{
                    let start=children.partition_point(|c|c.upper<lower);
                    let end=children.partition_point(|c|c.upper<upper);
                    if start==children.len(){continue;}
                    for child in children[start..children.len().min(end+1)].iter().rev(){
                        pending.push((RecordRef{physical:child.record.slot,logical:child.logical,
                            generation:child.record.generation,digest:child.record.digest},false));
                    }
                },
            }
        }
        for value in self.group.values(lower,upper){
            let (child,name)=match value{
                Value::Dirent{child,name}=>(*child,name),
                Value::Whiteout{name}=>(0,name),
                Value::OpaqueDirectory=>continue,
                _=>return Err(Error::InvalidEnvelope.into()),
            };
            if !visit(child,name)?{return Ok(());}
        }
        Ok(())
    }
}

/// A scoped read-only capability created by trusted mount setup, not
/// from a caller-selected inode. The raw storage/key/authority remain
/// exclusively borrowed, and no mutation API or inode identifier escapes.
pub struct ReadView<'s,'d,'id,D,A>{
    storage:&'s mut Storage<'d,D>,
    authority:&'s mut A,
    key:&'s DataKey,
    graph:VerifiedGraph,
    identity:Identity<'id>,
    root:u64,
    // Canonical mount destinations; trusted setup only. No raw handle
    // is returned to the user and no mount can modify either subtree.
    mounts:Vec<(String,u64)>,
}
impl<'s,'d,'id,D:BlockDevice,A:RootAuthority> ReadView<'s,'d,'id,D,A>{
    /// Trusted setup only. The scope must be a directory in the verified
    /// catalog. A user-supplied path cannot change this root.
    pub fn open(storage:&'s mut Storage<'d,D>,authority:&'s mut A,key:&'s DataKey,
        identity:Identity<'id>,scope:u64,max_slots:u64)->Result<Self>
    {
        let graph=storage.verify_current(key,max_slots)?;
        storage.check_catalog(authority,&graph,key)?;
        storage.enforce_floor(authority,&graph,None)?;
        if storage.root_staged || !storage.staged.is_empty(){return Err(Error::Authentication.into());}
        let mut view=Self{storage,authority,key,graph,identity,root:scope,mounts:Vec::new()};
        let stat=view.inode(scope)?;
        if stat.file_type!=layout::FT_DIR{return Err(ViewError::NotDirectory);}
        view.check()?;
        Ok(view)
    }
    /// Trusted mount setup. Attach a read-only directory scope from the
    /// same authenticated catalog at an existing directory. Parent mounts
    /// must be admitted before their descendants. No hidden fallback and
    /// no mount on "/" or over a symlink/non-directory. This is not a
    /// userspace operation or an authorization to accept inode IDs from it.
    pub fn mount_directory(&mut self,destination:&str,scope:u64)->Result<()>{
        let result=(||{
            if destination=="/" ||
                components(destination)?.any(|p|p==".socker-ocultos"){
                return Err(ViewError::InvalidPath);
            }
            if self.mounts.iter().any(|(p,_)|p==destination ||
                p.strip_prefix(destination).is_some_and(|s|s.starts_with('/'))){
                return Err(ViewError::InvalidPath);
            }
            let (_,covered)=self.resolve(destination)?;
            let target=self.inode(scope)?;
            if covered.file_type!=layout::FT_DIR || target.file_type!=layout::FT_DIR{
                return Err(ViewError::NotDirectory);
            }
            if !permissions::permits(self.identity,covered.permissions,Access::SEARCH) ||
                !permissions::permits(self.identity,target.permissions,Access::SEARCH){
                return Err(ViewError::Denied);
            }
            self.mounts.try_reserve(1).map_err(|_|ViewError::Limit)?;
            Ok(())
        })();
        self.finish(result)?;
        self.mounts.push((String::from(destination),scope));
        Ok(())
    }

    // Only the offline overlay writer may consume an independent
    // lower view. No nested mounts, changed identity or same-volume
    // aliases. The caller must retain both exclusive volume leases.
    pub(super) fn check_overlay_source(&mut self,id:Identity<'_>,upper:RootPin)->Result<()>{
        self.check()?;
        let pin=self.storage.active_pin;
        if !self.mounts.is_empty() || pin.device==upper.device || pin.binding==upper.binding
            || self.identity.uid!=id.uid || self.identity.gid!=id.gid
            || !self.identity.groups.iter().all(|g|id.groups.contains(g))
            || !id.groups.iter().all(|g|self.identity.groups.contains(g))
        {return Err(ViewError::Denied);}
        Ok(())
    }

    fn check(&mut self)->Result<()>{
        if let Err(e)=self.storage.check_catalog(self.authority,&self.graph,self.key){
            self.storage.fenced=true;
            return Err(e.into());
        }
        Ok(())
    }
    fn inode(&mut self,ino:u64)->Result<Stat>{
        let item=self.storage.find_item(&self.graph,self.key,Key::inode(ino))?
            .ok_or(ViewError::NotFound)?;
        let Value::Inode{file_type,size,mtime,nlink,permissions}=item.value else{
            return Err(Error::InvalidEnvelope.into());
        };
        Ok(Stat{file_type,size,mtime,nlink,permissions})
    }
    fn resolve(&mut self,path:&str)->Result<(u64,Stat)>{
        self.check()?;
        let mut ino=self.root;
        let mut stat=self.inode(ino)?;
        let mut prefix=String::new();
        for component in components(path)?{
            prefix.push('/');prefix.push_str(component);
            if stat.file_type!=layout::FT_DIR{return Err(ViewError::NotDirectory);}
            if !permissions::permits(self.identity,stat.permissions,Access::SEARCH){
                return Err(ViewError::Denied);
            }
            let mut found=None;
            self.storage.visit_dirents(&self.graph,self.key,ino,|child,name|{
                if name==component.as_bytes(){found=Some(child);return Ok(false);}
                Ok(true)
            })?;
            ino=found.ok_or(ViewError::NotFound)?;
            if ino==0{return Err(ViewError::Whiteout);}
            stat=self.inode(ino)?;
            // No implicit traversal outside the scope through symlinks.
            if stat.file_type==layout::FT_SYMLINK{return Err(ViewError::Symlink);}
            if let Some((_,scope))=self.mounts.iter().find(|(p,_)|p==&prefix){
                let scope=*scope;
                if stat.file_type!=layout::FT_DIR{return Err(ViewError::NotDirectory);}
                if !permissions::permits(self.identity,stat.permissions,Access::SEARCH){
                    return Err(ViewError::Denied);
                }
                ino=scope;
                stat=self.inode(ino)?;
                if stat.file_type!=layout::FT_DIR{return Err(Error::Authentication.into());}
                if !permissions::permits(self.identity,stat.permissions,Access::SEARCH){
                    return Err(ViewError::Denied);
                }
            }
        }
        Ok((ino,stat))
    }
    // Inode anchors are private to the sealed direct-volume adapter.
    // Never admit a caller-supplied inode. The original lookup proves
    // scope; subsequent relative traversal uses only verified dirents.
    fn direct_anchor(&mut self,path:&str,directory:bool)->Result<Option<u64>>{
        if !self.mounts.is_empty(){return Ok(None);}
        let result=(||{
            let (ino,stat)=self.resolve(path)?;
            self.anchor_access(stat,directory)?;
            Ok(Some(ino))
        })();
        self.finish(result)
    }
    fn anchor_access(&self,stat:Stat,directory:bool)->Result<()>{
        if directory{
            if stat.file_type!=layout::FT_DIR{return Err(ViewError::NotDirectory);}
            if !permissions::permits(self.identity,stat.permissions,Access::LIST_DIRECTORY){
                return Err(ViewError::Denied);
            }
        }else{
            if stat.file_type!=layout::FT_FILE{return Err(ViewError::NotFile);}
            if !permissions::permits(self.identity,stat.permissions,Access::READ){
                return Err(ViewError::Denied);
            }
        }
        Ok(())
    }
    fn direct_relative(&mut self,mut ino:u64,relative:&str,directory:bool)->Result<u64>{
        let result=(||{
            self.check()?;
            if !self.mounts.is_empty() || relative.is_empty() || relative.len()>MAX_PATH_BYTES{
                return Err(ViewError::InvalidPath);
            }
            let mut stat=self.inode(ino)?;
            for part in relative.split('/'){
                if part.is_empty() || part=="." || part==".." || part==".socker-ocultos"
                    || part.len()>layout::NAME_MAX || part.as_bytes().contains(&0){
                    return Err(ViewError::InvalidPath);
                }
                if stat.file_type!=layout::FT_DIR{return Err(ViewError::NotDirectory);}
                if !permissions::permits(self.identity,stat.permissions,Access::SEARCH){
                    return Err(ViewError::Denied);
                }
                let mut found=None;
                self.storage.visit_dirents(&self.graph,self.key,ino,|child,name|{
                    if name==part.as_bytes(){found=Some(child);return Ok(false);}
                    Ok(true)
                })?;
                ino=found.ok_or(ViewError::NotFound)?;
                if ino==0{return Err(ViewError::Whiteout);}
                stat=self.inode(ino)?;
                if stat.file_type==layout::FT_SYMLINK{return Err(ViewError::Symlink);}
            }
            self.anchor_access(stat,directory)?;
            Ok(ino)
        })();
        self.finish(result)
    }
    // Internal single-component resolution for a layered inode anchor.
    // SEARCH is checked on the actual parent, and no final READ/LIST
    // permission is needed until the visible winner has been selected.
    fn direct_child(&mut self,parent:u64,part:&str)->Result<(u64,Stat)>{
        let result=(||{self.check()?;self.child(parent,part)})();
        self.finish(result)
    }
    /// The caller checks the pin before and after.
    fn child(&mut self,parent:u64,part:&str)->Result<(u64,Stat)>{
        let (ino,stat)=self.child_or_link(parent,part)?;
        if stat.file_type==layout::FT_SYMLINK{return Err(ViewError::Symlink);}
        Ok((ino,stat))
    }
    fn child_or_link(&mut self,parent:u64,part:&str)->Result<(u64,Stat)>{
        if !self.mounts.is_empty() || part.is_empty() || part=="." || part==".." ||
            part==".socker-ocultos" || part.len()>layout::NAME_MAX ||
            part.contains('/') || part.as_bytes().contains(&0){
            return Err(ViewError::InvalidPath);
        }
        let stat=self.inode(parent)?;
        if stat.file_type!=layout::FT_DIR{return Err(ViewError::NotDirectory);}
        if !permissions::permits(self.identity,stat.permissions,Access::SEARCH){
            return Err(ViewError::Denied);
        }
        let mut child=None;
        self.storage.visit_dirents(&self.graph,self.key,parent,|ino,name|{
            if name==part.as_bytes(){child=Some(ino);return Ok(false);}
            Ok(true)
        })?;
        let ino=child.ok_or(ViewError::NotFound)?;
        if ino==0{return Err(ViewError::Whiteout);}
        // A present dirent with a missing inode is corruption, not
        // absence. In particular it must never expose a lower layer.
        let stat=self.inode(ino).map_err(|e|if e==ViewError::NotFound{
            ViewError::Storage(Error::Authentication)
        }else{e})?;
        Ok((ino,stat))
    }
    fn direct_opaque(&mut self,ino:u64)->Result<bool>{
        let result=(||{
            self.check()?;
            if self.inode(ino)?.file_type!=layout::FT_DIR{return Err(ViewError::NotDirectory);}
            Ok(self.storage.find_item(&self.graph,self.key,encrypted_catalog::opaque_key(ino))?
                .is_some_and(|item|matches!(item.value,Value::OpaqueDirectory)))
        })();self.finish(result)
    }
    fn direct_access(&mut self,ino:u64,dir:bool)->Result<()>{
        let result=(||{self.check()?;let stat=self.inode(ino)?;self.anchor_access(stat,dir)})();
        self.finish(result)
    }
    fn direct_search(&mut self,ino:u64)->Result<()>{
        let result=(||{
            self.check()?;let stat=self.inode(ino)?;
            if stat.file_type!=layout::FT_DIR{return Err(ViewError::NotDirectory);}
            if !permissions::permits(self.identity,stat.permissions,Access::SEARCH){return Err(ViewError::Denied);}
            Ok(())
        })();self.finish(result)
    }
    fn direct_stat(&mut self,ino:u64)->Result<Stat>{
        let result=(||{self.check()?;self.inode(ino)})();
        self.finish(result)
    }
    fn direct_read(&mut self,ino:u64,offset:u64,out:&mut [u8])->Result<usize>{
        out.fill(0);
        let result=(||{
            self.check()?;
            let stat=self.inode(ino)?;
            self.anchor_access(stat,false)?;
            Ok(self.storage.read_catalog_file(self.authority,&self.graph,self.key,ino,offset,out)?)
        })();
        let result=self.finish(result);
        if result.is_err(){out.fill(0);}
        result
    }
    fn direct_next(&mut self,ino:u64,after:Option<&str>)->Result<Option<(String,bool)>>{
        let result=(||{
            self.check()?;
            let stat=self.inode(ino)?;
            self.anchor_access(stat,true)?;
            self.next_inode_entry(ino,after)
        })();
        self.finish(result)
    }

    fn finish<T>(&mut self,result:Result<T>)->Result<T>{
        if matches!(&result,Err(ViewError::Storage(_))){self.storage.fenced=true;return result;}
        self.check()?;
        result
    }
    // Namespace admission must test SEARCH on the directory itself,
    // not merely stat it (which only needs search on its ancestors).
    fn searchable_directory(&mut self,path:&str)->Result<()>{
        let result=(||{
            let (_,stat)=self.resolve(path)?;
            if stat.file_type!=layout::FT_DIR{return Err(ViewError::NotDirectory);}
            if !permissions::permits(self.identity,stat.permissions,Access::SEARCH){
                return Err(ViewError::Denied);
            }
            Ok(())
        })();
        self.finish(result)
    }

    // Internal authenticated barrier lookup; never return the marker
    // as a directory entry or infer opacity from absent data.
    fn opaque_directory(&mut self,path:&str)->Result<bool>{
        let result=(||{
            let (ino,stat)=self.resolve(path)?;
            if stat.file_type!=layout::FT_DIR{return Err(ViewError::NotDirectory);}
            match self.storage.find_item(&self.graph,self.key,encrypted_catalog::opaque_key(ino))?{
                Some(item) if matches!(item.value,Value::OpaqueDirectory)=>Ok(true),
                _=>Ok(false),
            }
        })();
        self.finish(result)
    }

    /// Internal sparse copy plan. The verified graph already proves
    /// ownership, uniqueness and bounds of every extent. Do not iterate
    /// over logical holes or expose physical addresses to the caller.
    pub(super) fn copy_offsets(&mut self,path:&str,limit:usize)->Result<Vec<u64>>{
        let result=(||{
            let (ino,stat)=self.resolve(path)?;
            if stat.file_type!=layout::FT_FILE{return Err(ViewError::NotFile);}
            if !permissions::permits(self.identity,stat.permissions,Access::READ){
                return Err(ViewError::Denied);
            }
            let mut offsets=Vec::new();
            for child in self.graph.references().values(){
                if child.kind!=block::Kind::Data || child.owner!=ino{continue;}
                if offsets.len()==limit{return Err(ViewError::Limit);}
                let offset=child.record.logical.checked_mul(BLOCK_SIZE as u64)
                    .ok_or(Error::InvalidEnvelope)?;
                if offset>=stat.size || offset.checked_add(BLOCK_SIZE as u64).is_none(){
                    return Err(Error::Authentication.into());
                }
                offsets.try_reserve(1).map_err(|_|ViewError::Limit)?;
                offsets.push(offset);
            }
            offsets.sort_unstable();
            if offsets.windows(2).any(|w|w[0]==w[1]){
                return Err(Error::Authentication.into());
            }
            Ok(offsets)
        })();
        self.finish(result)
    }

    /// Internal tree-copy enumeration, not a userspace readdir request.
    /// The caller supplies the remaining destination catalog budget.
    /// The authenticated source graph bounds traversal work; negative
    /// entries and opacity are not copied as visible names.
    pub(super) fn copy_child_names(&mut self,path:&str,limit:usize)->Result<Vec<String>>{
        let result=(||{
            let (ino,stat)=self.resolve(path)?;
            if stat.file_type!=layout::FT_DIR{return Err(ViewError::NotDirectory);}
            if !permissions::permits(self.identity,stat.permissions,Access::LIST_DIRECTORY){
                return Err(ViewError::Denied);
            }
            let mut names=Vec::new();
            self.storage.visit_dirents(&self.graph,self.key,ino,|child,name|{
                if child==0{return Ok(true);}
                if names.len()==limit{return Err(ViewError::Limit);}
                let name=core::str::from_utf8(name).map_err(|_|Error::InvalidEnvelope)?;
                let mut owned=String::new();
                owned.try_reserve_exact(name.len()).map_err(|_|ViewError::Limit)?;
                owned.push_str(name);
                names.try_reserve(1).map_err(|_|ViewError::Limit)?;
                names.push(owned);
                Ok(true)
            })?;
            names.sort_unstable();
            Ok(names)
        })();
        self.finish(result)
    }

    // Test harness only: emulate the missing privileged terminal
    // journal publisher without exposing inode identities in Stat.
    #[cfg(all(test,feature="a2-confirmation"))]
    pub(super) fn ota_fixture_inode(&mut self,path:&str)->Result<u64>{
        let result=self.resolve(path).map(|(ino,_)|ino);
        self.finish(result)
    }

    /// Read a bounded durable OTA record from this same pinned root.
    /// No alias or whiteout is treated as an absent record.
    #[cfg(feature="a2-confirmation")]
    pub(in crate::encrypted_storage) fn ota_record(&mut self,path:&str,max:usize)
        ->Result<Option<Vec<u8>>>{
        let result=(||{
            if self.root!=1 || !self.mounts.is_empty(){return Err(ViewError::Denied);}
            let (ino,stat)=match self.resolve(path){
                Ok(found)=>found,
                Err(ViewError::NotFound)=>return Ok(None),
                Err(e)=>return Err(e),
            };
            let size=usize::try_from(stat.size).map_err(|_|ViewError::Limit)?;
            if stat.file_type!=layout::FT_FILE || size>max{return Err(ViewError::Limit);}
            let item=self.storage.find_item(&self.graph,self.key,Key::inode(ino))?
                .ok_or(ViewError::Storage(Error::Authentication))?;
            if !matches!(item.value,Value::Inode{nlink:1,..}){
                return Err(ViewError::Storage(Error::Authentication));
            }
            let mut out=Vec::new();out.try_reserve_exact(size).map_err(|_|ViewError::Limit)?;
            out.resize(size,0);
            for (i,chunk) in out.chunks_mut(BLOCK_SIZE).enumerate(){
                if self.read(path,(i as u64)*BLOCK_SIZE as u64,chunk)?!=chunk.len(){
                    return Err(ViewError::Storage(Error::Authentication));
                }
            }
            if self.stat(path)?!=stat{return Err(ViewError::Storage(Error::Authentication));}
            Ok(Some(out))
        })();self.finish(result)
    }

    /// Measure an individual staged/backup file without allocating it
    /// in RAM. Missing is distinct from an unreadable or aliased file.
    #[cfg(feature="a2-confirmation")]
    pub(in crate::encrypted_storage) fn ota_measure_file(&mut self,path:&str,max:u64)
        ->Result<Option<soso_update_core::txn::journal::Contenido>>{
        let result=(||{
            if self.root!=1 || !self.mounts.is_empty(){return Err(ViewError::Denied);}
            self.check()?;
            let (ino,stat)=match self.resolve(path){
                Ok(found)=>found,
                Err(ViewError::NotFound)=>return Ok(None),
                Err(e)=>return Err(e),
            };
            if stat.file_type!=layout::FT_FILE || stat.size>max{return Err(ViewError::Limit);}
            let item=self.storage.find_item(&self.graph,self.key,Key::inode(ino))?
                .ok_or(ViewError::Storage(Error::Authentication))?;
            if !matches!(item.value,Value::Inode{nlink:1,..}){
                return Err(ViewError::Storage(Error::Authentication));
            }
            let mut scratch=zeroize::Zeroizing::new([0;BLOCK_SIZE]);
            let mut meter=soso_update_core::txn::journal::Medidor::default();
            let mut offset=0;
            while offset<stat.size{
                let n=(stat.size-offset).min(BLOCK_SIZE as u64) as usize;
                if self.read(path,offset,&mut scratch[..n])?!=n{
                    return Err(ViewError::Storage(Error::Authentication));
                }
                meter.tramo(&scratch[..n]);offset+=n as u64;
            }
            if self.stat(path)?!=stat{return Err(ViewError::Storage(Error::Authentication));}
            Ok(Some(meter.fin()))
        })();self.finish(result)
    }

    /// Offline OTA measurement of the entire managed tree in this
    /// authenticated catalog. No overlay, aliases, whiteouts or special
    /// files may represent a managed path. Use the existing native
    /// protocol's inventory bounds, and hash contents in fixed chunks.
    #[cfg(feature="a2-confirmation")]
    pub(in crate::encrypted_storage) fn ota_inventory(&mut self)
        ->Result<BTreeMap<String,soso_update_core::txn::native_plan::FileImage>>{
        use soso_update_core::txn::{native_plan::FileImage,metadata::FileMetadata,
            journal::Medidor,history::MAX_ENTRADAS};
        let result=(||{
            if self.root!=1 || !self.mounts.is_empty(){return Err(ViewError::Denied);}
            self.check()?;
            let mut pending=alloc::vec![String::from("/etc"),String::from("/lib"),String::from("/bin")];
            let mut files=BTreeMap::new();
            let mut visited=0usize;
            let mut scratch=zeroize::Zeroizing::new([0u8;BLOCK_SIZE]);
            while let Some(directory)=pending.pop(){
                self.listable_directory(&directory)?;
                let mut after=None::<String>;
                while let Some((name,whiteout))=self.next_entry(&directory,after.as_deref())?{
                    let path=alloc::format!("{directory}/{name}");
                    after=Some(name);
                    let relative=&path[1..];
                    if !soso_update_core::es_inventario_nativo(relative){continue;}
                    visited=visited.checked_add(1).ok_or(ViewError::Limit)?;
                    if visited>MAX_ENTRADAS{return Err(ViewError::Limit);}
                    if whiteout{return Err(ViewError::Whiteout);}
                    let (ino,stat)=self.resolve(&path)?;
                    match stat.file_type{
                        layout::FT_DIR=>pending.push(path),
                        layout::FT_FILE=>{
                            let item=self.storage.find_item(&self.graph,self.key,Key::inode(ino))?
                                .ok_or(ViewError::Storage(Error::Authentication))?;
                            if !matches!(item.value,Value::Inode{nlink:1,..}){
                                return Err(ViewError::Storage(Error::Authentication));
                            }
                            let mut meter=Medidor::default();
                            let mut offset=0u64;
                            while offset<stat.size{
                                let n=(stat.size-offset).min(BLOCK_SIZE as u64) as usize;
                                if self.read(&path,offset,&mut scratch[..n])?!=n{
                                    return Err(ViewError::Storage(Error::Authentication));
                                }
                                meter.tramo(&scratch[..n]);offset+=n as u64;
                            }
                            if self.stat(&path)?!=stat{return Err(ViewError::Storage(Error::Authentication));}
                            if files.insert(relative.into(),FileImage{content:meter.fin(),
                                metadata:FileMetadata{uid:stat.permissions.uid,gid:stat.permissions.gid,
                                    mode:stat.permissions.mode,mtime:stat.mtime}}).is_some(){
                                return Err(ViewError::Storage(Error::Authentication));
                            }
                        },
                        _=>return Err(ViewError::NotFile),
                    }
                }
            }
            if !files.contains_key("etc/soso-release"){return Err(ViewError::NotFound);}
            Ok(files)
        })();self.finish(result)
    }

    pub fn stat(&mut self,path:&str)->Result<Stat>{
        let result=self.resolve(path).map(|(_,stat)|stat);
        self.finish(result)
    }
    /// Full listing with an explicit caller-supplied result budget.
    /// No fixed ceiling on the directory itself; use next_entry for
    /// incremental enumeration instead of allocating the entire list.
    pub fn list(&mut self,path:&str,limit:usize)->Result<Vec<String>>{
        self.copy_child_names(path,limit)
    }

    fn listable_directory(&mut self,path:&str)->Result<()>{
        let result=(||{
            let (_,stat)=self.resolve(path)?;
            if stat.file_type!=layout::FT_DIR{return Err(ViewError::NotDirectory);}
            if !permissions::permits(self.identity,stat.permissions,Access::LIST_DIRECTORY){
                return Err(ViewError::Denied);
            }
            Ok(())
        })();
        self.finish(result)
    }

    // One lexical successor, including negative entries for the overlay
    // resolver. The authenticated B+ directory is keyed by name hash,
    // so scan it with bounded memory rather than cache every name.
    fn next_entry(&mut self,path:&str,after:Option<&str>)->Result<Option<(String,bool)>>{
        let result=(||{
            let (ino,stat)=self.resolve(path)?;
            if stat.file_type!=layout::FT_DIR{return Err(ViewError::NotDirectory);}
            if !permissions::permits(self.identity,stat.permissions,Access::LIST_DIRECTORY){
                return Err(ViewError::Denied);
            }
            self.next_inode_entry(ino,after)
        })();
        self.finish(result)
    }

    fn next_inode_entry(&mut self,ino:u64,after:Option<&str>)->Result<Option<(String,bool)>>{
            let mut best:Option<(String,bool)>=None;
            self.storage.visit_dirents(&self.graph,self.key,ino,|child,name|{
                let name=core::str::from_utf8(name).map_err(|_|Error::InvalidEnvelope)?;
                if after.is_some_and(|p|name<=p) ||
                    best.as_ref().is_some_and(|(p,_)|name>=p.as_str()){
                    return Ok(true);
                }
                let mut owned=String::new();
                owned.try_reserve_exact(name.len()).map_err(|_|ViewError::Limit)?;
                owned.push_str(name);
                best=Some((owned,child==0));
                Ok(true)
            })?;
            Ok(best)
    }

    pub fn read(&mut self,path:&str,offset:u64,out:&mut [u8])->Result<usize>{
        out.fill(0);
        let result=(||{
            let (ino,stat)=self.resolve(path)?;
            if stat.file_type!=layout::FT_FILE{return Err(ViewError::NotFile);}
            if !permissions::permits(self.identity,stat.permissions,Access::READ){
                return Err(ViewError::Denied);
            }
            Ok(self.storage.read_catalog_file(self.authority,&self.graph,self.key,ino,offset,out)?)
        })();
        let result=self.finish(result);
        if result.is_err(){out.fill(0);}
        result
    }
}
