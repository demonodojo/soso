//! Read-only namespace across independently authenticated encrypted
//! catalogs. The trusted setup owns all sessions and the pool/volume
//! leases. No arbitrary backend implementation or raw inode escape.
//! Mounts replace a subtree: they are NOT union overlays, and a failure
//! in a mounted catalog must never fall back to the covered subtree.
use super::*;
use alloc::boxed::Box;
mod layers;
pub use layers::Layers;
pub mod handles;

// Private anchors carry verified backend identities, never raw user
// inode numbers. A union directory retains its ordered visible parents.
enum CatalogAnchor{Single(u64),Layers(Vec<(usize,u64)>)}
struct NamespaceAnchor{mount:usize,catalog:CatalogAnchor}
impl CatalogAnchor{
    fn single(&self)->Result<u64>{
        match self{Self::Single(ino)=>Ok(*ino),_=>Err(ViewError::Denied)}
    }
    fn layers(&self)->Result<&[(usize,u64)]>{
        match self{Self::Layers(rows) if !rows.is_empty()=>Ok(rows),_=>Err(ViewError::Denied)}
    }
}

// Private object-safe adapter: only the verified ReadView can be
// installed. Different devices and authorities need not share a type.
trait Catalog {
    fn check(&mut self)->Result<()>;
    fn identity(&self)->Identity<'_>;
    fn pins(&self,out:&mut Vec<RootPin>);
    fn searchable_directory(&mut self,path:&str)->Result<()>;
    fn stat(&mut self,path:&str)->Result<Stat>;
    fn opaque_directory(&mut self,path:&str)->Result<bool>;
    fn list(&mut self,path:&str,limit:usize)->Result<Vec<String>>;
    fn listable_directory(&mut self,path:&str)->Result<()>;
    fn next_entry(&mut self,path:&str,after:Option<&str>)->Result<Option<(String,bool)>>;
    fn read(&mut self,path:&str,offset:u64,out:&mut [u8])->Result<usize>;
    fn direct_anchor(&mut self,_path:&str,_dir:bool)->Result<Option<CatalogAnchor>>{Ok(None)}
    fn direct_relative(&mut self,_anchor:&CatalogAnchor,_path:&str,_dir:bool)->Result<CatalogAnchor>{Err(ViewError::Denied)}
    fn direct_stat(&mut self,_anchor:&CatalogAnchor)->Result<Stat>{Err(ViewError::Denied)}
    fn direct_read(&mut self,_anchor:&CatalogAnchor,_offset:u64,out:&mut [u8])->Result<usize>{out.fill(0);Err(ViewError::Denied)}
    fn direct_next(&mut self,_anchor:&CatalogAnchor,_after:Option<&str>)->Result<Option<(String,bool)>>{Err(ViewError::Denied)}
    fn direct_child(&mut self,_ino:u64,_part:&str)->Result<(u64,Stat)>{Err(ViewError::Denied)}
    fn direct_opaque(&mut self,_ino:u64)->Result<bool>{Err(ViewError::Denied)}
    fn direct_access(&mut self,_ino:u64,_dir:bool)->Result<()>{Err(ViewError::Denied)}
    fn direct_search(&mut self,_ino:u64)->Result<()>{Err(ViewError::Denied)}
}
impl<D:BlockDevice,A:RootAuthority> Catalog for ReadView<'_,'_,'_,D,A>{
    fn check(&mut self)->Result<()>{ReadView::check(self)}
    fn direct_anchor(&mut self,path:&str,dir:bool)->Result<Option<CatalogAnchor>>{
        Ok(ReadView::direct_anchor(self,path,dir)?.map(CatalogAnchor::Single))
    }
    fn direct_relative(&mut self,anchor:&CatalogAnchor,path:&str,dir:bool)->Result<CatalogAnchor>{
        Ok(CatalogAnchor::Single(ReadView::direct_relative(self,anchor.single()?,path,dir)?))
    }
    fn direct_stat(&mut self,anchor:&CatalogAnchor)->Result<Stat>{ReadView::direct_stat(self,anchor.single()?)}
    fn direct_read(&mut self,anchor:&CatalogAnchor,offset:u64,out:&mut [u8])->Result<usize>{
        out.fill(0);ReadView::direct_read(self,anchor.single()?,offset,out)
    }
    fn direct_next(&mut self,anchor:&CatalogAnchor,after:Option<&str>)->Result<Option<(String,bool)>>{
        ReadView::direct_next(self,anchor.single()?,after)
    }
    fn direct_child(&mut self,ino:u64,part:&str)->Result<(u64,Stat)>{ReadView::direct_child(self,ino,part)}
    fn direct_opaque(&mut self,ino:u64)->Result<bool>{ReadView::direct_opaque(self,ino)}
    fn direct_access(&mut self,ino:u64,dir:bool)->Result<()>{ReadView::direct_access(self,ino,dir)}
    fn direct_search(&mut self,ino:u64)->Result<()>{ReadView::direct_search(self,ino)}
    fn identity(&self)->Identity<'_>{self.identity}
    fn pins(&self,out:&mut Vec<RootPin>){out.push(self.storage.active_pin);}
    fn searchable_directory(&mut self,path:&str)->Result<()>{ReadView::searchable_directory(self,path)}
    fn stat(&mut self,path:&str)->Result<Stat>{ReadView::stat(self,path)}
    fn opaque_directory(&mut self,path:&str)->Result<bool>{ReadView::opaque_directory(self,path)}
    fn list(&mut self,path:&str,limit:usize)->Result<Vec<String>>{ReadView::list(self,path,limit)}
    fn listable_directory(&mut self,path:&str)->Result<()>{ReadView::listable_directory(self,path)}
    fn next_entry(&mut self,path:&str,after:Option<&str>)->Result<Option<(String,bool)>>{ReadView::next_entry(self,path,after)}
    fn read(&mut self,path:&str,offset:u64,out:&mut [u8])->Result<usize>{
        ReadView::read(self,path,offset,out)
    }
}
struct Mount<'a>{destination:String,catalog:Box<dyn Catalog+'a>}

fn relative<'a>(destination:&str,path:&'a str)->Option<&'a str>{
    if destination=="/"{return Some(path);}
    let suffix=path.strip_prefix(destination)?;
    if suffix.is_empty(){Some("/")}else if suffix.starts_with('/'){Some(suffix)}else{None}
}

fn same_identity(a:Identity<'_>,b:Identity<'_>)->bool{
    a.uid==b.uid && a.gid==b.gid &&
        a.groups.iter().all(|g|b.groups.contains(g)) &&
        b.groups.iter().all(|g|a.groups.contains(g))
}

/// Trusted, immutable once sealed. Each backend is separately pinned,
/// and every operation checks ALL pins before and after routing.
/// A stale/unavailable backend fences the entire namespace. No mutable
/// mount table, unmount or descriptor sharing with userspace.
pub struct Namespace<'a>{
    mounts:Vec<Mount<'a>>,
    sealed:bool,
    fenced:bool,
}
impl<'a> Namespace<'a>{
    pub fn new<'s:'a,'d:'a,'id:'a,D:BlockDevice+'a,A:RootAuthority+'a>(
        mut root:ReadView<'s,'d,'id,D,A>)->Result<Self>
    {
        root.searchable_directory("/")?;
        Ok(Self{mounts:alloc::vec![Mount{destination:String::from("/"),catalog:Box::new(root)}],
            sealed:false,fenced:false})
    }

    fn check(&mut self)->Result<()>{
        if self.fenced{return Err(Error::Authentication.into());}
        for mount in &mut self.mounts{
            if let Err(e)=mount.catalog.check(){
                self.fenced=true;
                return Err(e);
            }
        }
        Ok(())
    }

    // Longest whole-component prefix only; '/data2' is not '/data'.
    // Covered directory checks are repeated for each crossed mount,
    // from outermost to innermost. The mount table is frozen for I/O.
    fn route(&mut self,path:&str)->Result<(usize,usize)>{
        components(path)?.for_each(drop);
        let mut selected=0;
        for i in 1..self.mounts.len(){
            let dest=&self.mounts[i].destination;
            if relative(dest,path).is_some(){
                // Admission order guarantees that any matching parent
                // precedes its child; disjoint paths cannot both match.
                let covered=relative(&self.mounts[selected].destination,dest)
                    .ok_or(ViewError::InvalidPath)?;
                // Avoid aliasing two Vec elements across a mutable call.
                let covered=String::from(covered);
                self.mounts[selected].catalog.searchable_directory(&covered)?;
                self.mounts[i].catalog.searchable_directory("/")?;
                selected=i;
            }
        }
        let len=if selected==0{0}else{self.mounts[selected].destination.len()};
        Ok((selected,len))
    }

    fn finish<T>(&mut self,result:Result<T>)->Result<T>{
        if matches!(&result,Err(ViewError::Storage(_))){
            self.fenced=true;
            return result;
        }
        self.check()?;
        result.map_err(|e|if e==ViewError::Whiteout{ViewError::NotFound}else{e})
    }

    /// Admit a distinct independently verified volume at an existing
    /// directory. A backend with another credential set, device ID or
    /// provisioning binding collision is rejected. Parent-first order
    /// and exact component matching prevent rerouting admitted children.
    pub fn mount<'s:'a,'d:'a,'id:'a,D:BlockDevice+'a,A:RootAuthority+'a>(
        &mut self,destination:&str,view:ReadView<'s,'d,'id,D,A>)->Result<()>
    {
        self.admit(destination,Box::new(view))
    }

    /// Mount immutable ordered read-only layers from distinct catalogs.
    /// No copy-up, whiteouts or writable layer support.
    pub fn mount_layers(&mut self,destination:&str,layers:Layers<'a>)->Result<()>{
        self.admit(destination,Box::new(layers))
    }

    fn admit(&mut self,destination:&str,mut catalog:Box<dyn Catalog+'a>)->Result<()>{
        let result=(||{
            self.check()?;
            if self.sealed || destination=="/"
                || components(destination)?.any(|p|p==".socker-ocultos")
            {return Err(ViewError::InvalidPath);}
            if !same_identity(self.mounts[0].catalog.identity(),catalog.identity()){
                return Err(ViewError::Denied);
            }
            if self.mounts.iter().any(|m|m.destination==destination ||
                m.destination.strip_prefix(destination).is_some_and(|s|s.starts_with('/')))
            {return Err(ViewError::InvalidPath);}
            let mut used=Vec::new();
            for mount in &self.mounts{mount.catalog.pins(&mut used);}
            let mut proposed=Vec::new();
            catalog.pins(&mut proposed);
            for pin in proposed{
                if used.iter().any(|p|p.device==pin.device || p.binding==pin.binding){
                    return Err(ViewError::InvalidPath);
                }
                used.push(pin);
            }
            let (index,len)=self.route(destination)?;
            let suffix=if len==destination.len(){"/"}else{&destination[len..]};
            self.mounts[index].catalog.searchable_directory(suffix)?;
            catalog.searchable_directory("/")?;
            catalog.check()?;
            self.mounts.try_reserve(1).map_err(|_|ViewError::Limit)?;
            Ok(())
        })();
        self.finish(result)?;
        self.mounts.push(Mount{destination:String::from(destination),catalog});
        Ok(())
    }

    pub fn seal(&mut self)->Result<()>{
        self.check()?;
        self.sealed=true;
        Ok(())
    }

    fn ready(&mut self)->Result<()>{
        if !self.sealed{return Err(ViewError::Denied);}
        self.check()
    }

    // Directory-relative capabilities require SEARCH on the directory
    // itself, not just its ancestors. Used by the descriptor adapter.
    fn searchable_directory(&mut self,path:&str)->Result<()>{
        let result=(||{
            self.ready()?;
            let (i,len)=self.route(path)?;
            let suffix=if len==path.len(){"/"}else{&path[len..]};
            self.mounts[i].catalog.searchable_directory(suffix)
        })();
        self.finish(result)
    }

    // Anchor within the selected mount. A directory with nested mounts
    // must keep its namespace path so open_at cannot bypass a mount.
    // The catalog may decline an anchor for a merged directory.
    fn direct_anchor(&mut self,path:&str,dir:bool)->Result<Option<NamespaceAnchor>>{
        let result=(||{
            self.ready()?;
            let (mount,len)=self.route(path)?;
            if dir && self.mounts.iter().any(|m|m.destination!=path &&
                relative(path,&m.destination).is_some()){
                return Ok(None);
            }
            let suffix=if len==path.len(){"/"}else{&path[len..]};
            Ok(self.mounts[mount].catalog.direct_anchor(suffix,dir)?
                .map(|catalog|NamespaceAnchor{mount,catalog}))
        })();
        self.finish(result)
    }
    fn with_direct<T>(&mut self,anchor:&NamespaceAnchor,
        f:impl FnOnce(&mut dyn Catalog,&CatalogAnchor)->Result<T>)->Result<T>{
        self.ready()?;
        let mount=self.mounts.get_mut(anchor.mount).ok_or(ViewError::Denied)?;
        let result=f(mount.catalog.as_mut(),&anchor.catalog);
        self.finish(result)
    }
    fn direct_relative(&mut self,anchor:&NamespaceAnchor,path:&str,dir:bool)->Result<NamespaceAnchor>{
        let catalog=self.with_direct(anchor,|backend,ino|backend.direct_relative(ino,path,dir))?;
        Ok(NamespaceAnchor{mount:anchor.mount,catalog})
    }
    fn direct_next_name(&mut self,anchor:&NamespaceAnchor,after:Option<&str>)->Result<Option<String>>{
        self.with_direct(anchor,|catalog,ino|{
            let mut hidden:Option<String>=None;
            loop{
                match catalog.direct_next(ino,hidden.as_deref().or(after))?{
                    Some((name,true))=>hidden=Some(name),
                    Some((name,false))=>return Ok(Some(name)),
                    None=>return Ok(None),
                }
            }
        })
    }

    pub fn stat(&mut self,path:&str)->Result<Stat>{
        let result=(||{
            self.ready()?;
            let (i,len)=self.route(path)?;
            let suffix=if len==path.len(){"/"}else{&path[len..]};
            self.mounts[i].catalog.stat(suffix)
        })();
        self.finish(result)
    }

    // Opening a directory is independent of its number of entries.
    fn listable_directory(&mut self,path:&str)->Result<()>{
        let result=(||{
            self.ready()?;
            let (i,len)=self.route(path)?;
            let suffix=if len==path.len(){"/"}else{&path[len..]};
            self.mounts[i].catalog.listable_directory(suffix)
        })();
        self.finish(result)
    }

    /// Return the next visible name in lexical order. The sealed
    /// namespace and its immutable pins make this cursor stable.
    pub fn next_name(&mut self,path:&str,after:Option<&str>)->Result<Option<String>>{
        let result=(||{
            self.ready()?;
            let (i,len)=self.route(path)?;
            let suffix=if len==path.len(){"/"}else{&path[len..]};
            let mut hidden_cursor:Option<String>=None;
            loop{
                let cursor=hidden_cursor.as_deref().or(after);
                match self.mounts[i].catalog.next_entry(suffix,cursor)?{
                    Some((name,true))=>hidden_cursor=Some(name),
                    Some((name,false))=>return Ok(Some(name)),
                    None=>return Ok(None),
                }
            }
        })();
        self.finish(result)
    }

    pub fn list(&mut self,path:&str,limit:usize)->Result<Vec<String>>{
        let result=(||{
            self.ready()?;
            let (i,len)=self.route(path)?;
            let suffix=if len==path.len(){"/"}else{&path[len..]};
            self.mounts[i].catalog.list(suffix,limit)
        })();
        self.finish(result)
    }

    pub fn read(&mut self,path:&str,offset:u64,out:&mut [u8])->Result<usize>{
        out.fill(0);
        let result=(||{
            self.ready()?;
            let (i,len)=self.route(path)?;
            let suffix=if len==path.len(){"/"}else{&path[len..]};
            self.mounts[i].catalog.read(suffix,offset,out)
        })();
        let result=self.finish(result);
        if result.is_err(){out.fill(0);}
        result
    }
}

#[cfg(test)]
mod tests{
    use super::*;
    #[test]
    fn component_prefix_never_routes_sibling(){
        assert_eq!(relative("/data","/data"),Some("/"));
        assert_eq!(relative("/data","/data/file"),Some("/file"));
        assert_eq!(relative("/data","/data2/file"),None);
        assert_eq!(relative("/data","/database"),None);
        assert_eq!(relative("/","/data"),Some("/data"));
    }
}
