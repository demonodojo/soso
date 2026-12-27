//! Read-only namespace across independently authenticated encrypted
//! catalogs. The trusted setup owns all sessions and the pool/volume
//! leases. No arbitrary backend implementation or raw inode escape.
//! Mounts replace a subtree: they are NOT union overlays, and a failure
//! in a mounted catalog must never fall back to the covered subtree.
use super::*;
use alloc::boxed::Box;

// Private object-safe adapter: only the verified ReadView can be
// installed. Different devices and authorities need not share a type.
trait Catalog {
    fn check(&mut self)->Result<()>;
    fn identity(&self)->Identity<'_>;
    fn pin(&self)->RootPin;
    fn searchable_directory(&mut self,path:&str)->Result<()>;
    fn stat(&mut self,path:&str)->Result<Stat>;
    fn list(&mut self,path:&str,limit:usize)->Result<Vec<String>>;
    fn read(&mut self,path:&str,offset:u64,out:&mut [u8])->Result<usize>;
}
impl<D:BlockDevice,A:RootAuthority> Catalog for ReadView<'_,'_,'_,D,A>{
    fn check(&mut self)->Result<()>{ReadView::check(self)}
    fn identity(&self)->Identity<'_>{self.identity}
    fn pin(&self)->RootPin{self.storage.active_pin}
    fn searchable_directory(&mut self,path:&str)->Result<()>{ReadView::searchable_directory(self,path)}
    fn stat(&mut self,path:&str)->Result<Stat>{ReadView::stat(self,path)}
    fn list(&mut self,path:&str,limit:usize)->Result<Vec<String>>{ReadView::list(self,path,limit)}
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
        result
    }

    /// Admit a distinct independently verified volume at an existing
    /// directory. A backend with another credential set, device ID or
    /// provisioning binding collision is rejected. Parent-first order
    /// and exact component matching prevent rerouting admitted children.
    pub fn mount<'s:'a,'d:'a,'id:'a,D:BlockDevice+'a,A:RootAuthority+'a>(
        &mut self,destination:&str,mut view:ReadView<'s,'d,'id,D,A>)->Result<()>
    {
        let result=(||{
            self.check()?;
            if self.sealed || destination=="/" || self.mounts.len()>MAX_MOUNTS
                || components(destination)?.any(|p|p==".socker-ocultos")
            {return Err(ViewError::InvalidPath);}
            let pin=view.storage.active_pin;
            if !same_identity(self.mounts[0].catalog.identity(),view.identity){
                return Err(ViewError::Denied);
            }
            if self.mounts.iter().any(|m|m.destination==destination ||
                m.destination.strip_prefix(destination).is_some_and(|s|s.starts_with('/')) ||
                m.catalog.pin().device==pin.device || m.catalog.pin().binding==pin.binding)
            {return Err(ViewError::InvalidPath);}
            let (index,len)=self.route(destination)?;
            let suffix=if len==destination.len(){"/"}else{&destination[len..]};
            self.mounts[index].catalog.searchable_directory(suffix)?;
            view.searchable_directory("/")?;
            self.mounts.try_reserve(1).map_err(|_|ViewError::Limit)?;
            Ok(())
        })();
        self.finish(result)?;
        self.mounts.push(Mount{destination:String::from(destination),catalog:Box::new(view)});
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

    pub fn stat(&mut self,path:&str)->Result<Stat>{
        let result=(||{
            self.ready()?;
            let (i,len)=self.route(path)?;
            let suffix=if len==path.len(){"/"}else{&path[len..]};
            self.mounts[i].catalog.stat(suffix)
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
