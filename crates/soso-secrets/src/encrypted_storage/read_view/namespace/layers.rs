//! Immutable ordered union of independently verified catalog scopes.
//! Higher names shadow lower names; directories merge only across
//! consecutive directory entries. Authenticated whiteouts cut lower layers.
//! Only a genuine missing entry permits searching a lower layer.
use super::*;

const RESERVED:&str=".socker-ocultos";

pub struct Layers<'a>{
    layers:Vec<Box<dyn Catalog+'a>>,
    fenced:bool,
}
impl<'a> Layers<'a>{
    pub fn new<'s:'a,'d:'a,'id:'a,D:BlockDevice+'a,A:RootAuthority+'a>(
        mut upper:ReadView<'s,'d,'id,D,A>)->Result<Self>
    {
        if !upper.mounts.is_empty(){return Err(ViewError::InvalidPath);}
        upper.searchable_directory("/")?;
        Ok(Self{layers:alloc::vec![Box::new(upper)],fenced:false})
    }

    /// Append the next lower priority catalog. Trusted setup only.
    pub fn add_lower<'s:'a,'d:'a,'id:'a,D:BlockDevice+'a,A:RootAuthority+'a>(
        &mut self,mut lower:ReadView<'s,'d,'id,D,A>)->Result<()>
    {
        self.check()?;
        if !lower.mounts.is_empty(){return Err(ViewError::InvalidPath);}
        if !same_identity(self.layers[0].identity(),lower.identity){return Err(ViewError::Denied);}
        let pin=lower.storage.active_pin;
        let mut used=Vec::new();
        self.pins(&mut used);
        if used.iter().any(|p|p.device==pin.device || p.binding==pin.binding){
            return Err(ViewError::InvalidPath);
        }
        lower.searchable_directory("/")?;
        self.layers.try_reserve(1).map_err(|_|ViewError::Limit)?;
        self.layers.push(Box::new(lower));
        Ok(())
    }

    fn finish<T>(&mut self,result:Result<T>)->Result<T>{
        if matches!(&result,Err(ViewError::Storage(_))){
            self.fenced=true;
            return result;
        }
        self.check()?;
        result
    }

    // Resolve one component at a time in the set of parent directories
    // still visible from the previous step. Looking up the entire path
    // in successive layers would wrongly bypass a shadowing non-dir.
    fn resolve(&mut self,path:&str)->Result<(Stat,Vec<usize>)>{
        self.check()?;
        let parts=components(path)?;
        let mut active=Vec::new();
        for i in 0..self.layers.len(){
            active.push(i);
            if self.layers[i].opaque_directory("/")?{break;}
        }
        let mut stat=self.layers[0].stat("/")?;
        let mut prefix=String::new();
        for part in parts{
            if part==RESERVED{return Err(ViewError::InvalidPath);}
            if stat.file_type!=layout::FT_DIR{return Err(ViewError::NotDirectory);}
            prefix.push('/');prefix.push_str(part);
            let mut first:Option<Stat>=None;
            let mut visible=Vec::new();
            for index in active{
                match self.layers[index].stat(&prefix){
                    Err(ViewError::NotFound)=>continue,
                    Err(ViewError::Whiteout)=>break,
                    Err(e)=>return Err(e),
                    Ok(found)=>{
                        if first.is_none(){
                            first=Some(found);
                            visible.push(index);
                            if found.file_type!=layout::FT_DIR || self.layers[index].opaque_directory(&prefix)?{break;}
                        }else if found.file_type==layout::FT_DIR{
                            visible.push(index);
                            if self.layers[index].opaque_directory(&prefix)?{break;}
                        }else{
                            // A lower non-directory occludes still lower
                            // entries without replacing the upper dir.
                            break;
                        }
                    }
                }
            }
            stat=first.ok_or(ViewError::NotFound)?;
            active=visible;
        }
        Ok((stat,active))
    }
}
impl Catalog for Layers<'_>{
    fn check(&mut self)->Result<()>{
        if self.fenced{return Err(Error::Authentication.into());}
        for layer in &mut self.layers{
            if let Err(e)=layer.check(){self.fenced=true;return Err(e);}
        }
        Ok(())
    }
    fn direct_anchor(&mut self,path:&str,dir:bool)->Result<Option<CatalogAnchor>>{
        let result=(||{
            let (stat,active)=self.resolve(path)?;
            if dir && stat.file_type!=layout::FT_DIR{return Err(ViewError::NotDirectory);}
            if !dir && stat.file_type!=layout::FT_FILE{return Err(ViewError::NotFile);}
            let mut rows=Vec::new();
            rows.try_reserve_exact(active.len()).map_err(|_|ViewError::Limit)?;
            for index in active{
                let Some(anchor)=self.layers[index].direct_anchor(path,dir)? else{return Ok(None);};
                rows.push((index,anchor.single()?));
            }
            Ok(Some(CatalogAnchor::Layers(rows)))
        })();self.finish(result)
    }
    fn direct_relative(&mut self,anchor:&CatalogAnchor,path:&str,dir:bool)->Result<CatalogAnchor>{
        let result=(||{
            self.check()?;
            if path.is_empty() || path.len()>MAX_PATH_BYTES{return Err(ViewError::InvalidPath);}
            let mut parents=Vec::new();
            parents.try_reserve_exact(anchor.layers()?.len()).map_err(|_|ViewError::Limit)?;
            parents.extend_from_slice(anchor.layers()?);
            // The original path-based adapter required SEARCH on every
            // visible parent at open_at. Preserve that admission rule.
            for &(i,ino) in &parents{self.layers[i].direct_search(ino)?;}
            for part in path.split('/'){
                if part.is_empty() || part=="." || part==".." || part==RESERVED ||
                    part.len()>layout::NAME_MAX || part.as_bytes().contains(&0){
                    return Err(ViewError::InvalidPath);
                }
                let mut visible=Vec::new();
                visible.try_reserve_exact(parents.len()).map_err(|_|ViewError::Limit)?;
                for (i,parent) in parents{
                    match self.layers[i].direct_child(parent,part){
                        Err(ViewError::NotFound)=>continue,
                        Err(ViewError::Whiteout)=>break,
                        Err(e)=>return Err(e),
                        Ok((ino,stat))=>{
                            if visible.is_empty(){
                                visible.push((i,ino));
                                if stat.file_type!=layout::FT_DIR || self.layers[i].direct_opaque(ino)?{break;}
                            }else if stat.file_type==layout::FT_DIR{
                                visible.push((i,ino));
                                if self.layers[i].direct_opaque(ino)?{break;}
                            }else{break;}
                        }
                    }
                }
                if visible.is_empty(){return Err(ViewError::NotFound);}
                parents=visible;
            }
            for &(i,ino) in &parents{self.layers[i].direct_access(ino,dir)?;}
            Ok(CatalogAnchor::Layers(parents))
        })();self.finish(result)
    }
    fn direct_stat(&mut self,anchor:&CatalogAnchor)->Result<Stat>{
        let result=(||{self.check()?;let &(i,ino)=anchor.layers()?.first().ok_or(ViewError::Denied)?;
            self.layers[i].direct_stat(&CatalogAnchor::Single(ino))})();
        self.finish(result)
    }
    fn direct_read(&mut self,anchor:&CatalogAnchor,offset:u64,out:&mut [u8])->Result<usize>{
        out.fill(0);
        let result=(||{self.check()?;let rows=anchor.layers()?;
            if rows.len()!=1{return Err(ViewError::NotFile);}
            let (i,ino)=rows[0];self.layers[i].direct_read(&CatalogAnchor::Single(ino),offset,out)})();
        let result=self.finish(result);if result.is_err(){out.fill(0);}result
    }
    fn direct_next(&mut self,anchor:&CatalogAnchor,after:Option<&str>)->Result<Option<(String,bool)>>{
        let result=(||{
            self.check()?;
            let mut best:Option<(String,bool)>=None;
            for &(i,ino) in anchor.layers()?{
                if let Some((name,hidden))=self.layers[i].direct_next(&CatalogAnchor::Single(ino),after)?{
                    if name==RESERVED{return Err(ViewError::InvalidPath);}
                    if best.as_ref().is_none_or(|(p,_)|name.as_str()<p.as_str()){
                        best=Some((name,hidden));
                    }
                }
            }
            Ok(best)
        })();self.finish(result)
    }
    fn identity(&self)->Identity<'_>{self.layers[0].identity()}
    fn pins(&self,out:&mut Vec<RootPin>){
        for layer in &self.layers{layer.pins(out);}
    }
    fn searchable_directory(&mut self,path:&str)->Result<()>{
        let result=(||{
            let (stat,active)=self.resolve(path)?;
            if stat.file_type!=layout::FT_DIR{return Err(ViewError::NotDirectory);}
            for i in active{self.layers[i].searchable_directory(path)?;}
            Ok(())
        })();
        self.finish(result)
    }
    fn opaque_directory(&mut self,path:&str)->Result<bool>{
        let result=(||{
            let (stat,active)=self.resolve(path)?;
            if stat.file_type!=layout::FT_DIR{return Err(ViewError::NotDirectory);}
            for i in active{if self.layers[i].opaque_directory(path)?{return Ok(true);}}
            Ok(false)
        })();
        self.finish(result)
    }
    fn stat(&mut self,path:&str)->Result<Stat>{
        let result=self.resolve(path).map(|(stat,_)|stat);
        self.finish(result)
    }
    fn listable_directory(&mut self,path:&str)->Result<()>{
        let result=(||{
            let (stat,active)=self.resolve(path)?;
            if stat.file_type!=layout::FT_DIR{return Err(ViewError::NotDirectory);}
            for i in active{self.layers[i].listable_directory(path)?;}
            Ok(())
        })();
        self.finish(result)
    }

    fn next_entry(&mut self,path:&str,after:Option<&str>)->Result<Option<(String,bool)>>{
        let result=(||{
            let (stat,active)=self.resolve(path)?;
            if stat.file_type!=layout::FT_DIR{return Err(ViewError::NotDirectory);}
            let mut best:Option<(String,bool)>=None;
            // Each active layer supplies its lexical successor.
            // Equal names keep the higher priority entry, even a
            // whiteout. Every active layer must authorize enumeration.
            for i in active{
                if let Some((name,hidden))=self.layers[i].next_entry(path,after)?{
                    if name==RESERVED{return Err(ViewError::InvalidPath);}
                    if best.as_ref().is_none_or(|(p,_)|name.as_str()<p.as_str()){
                        best=Some((name,hidden));
                    }
                }
            }
            Ok(best)
        })();
        self.finish(result)
    }

    fn list(&mut self,path:&str,limit:usize)->Result<Vec<String>>{
        let result=(||{
            let mut names=Vec::new();
            let mut cursor:Option<String>=None;
            while let Some((name,hidden))=self.next_entry(path,cursor.as_deref())?{
                if !hidden{
                    if names.len()==limit{return Err(ViewError::Limit);}
                    let mut owned=String::new();
                    owned.try_reserve_exact(name.len()).map_err(|_|ViewError::Limit)?;
                    owned.push_str(&name);
                    names.try_reserve(1).map_err(|_|ViewError::Limit)?;
                    names.push(owned);
                }
                cursor=Some(name);
            }
            Ok(names)
        })();
        self.finish(result)
    }
    fn read(&mut self,path:&str,offset:u64,out:&mut [u8])->Result<usize>{
        out.fill(0);
        let result=(||{
            let (stat,active)=self.resolve(path)?;
            if stat.file_type!=layout::FT_FILE{return Err(ViewError::NotFile);}
            // Never try another layer if this read is denied or fails.
            self.layers[active[0]].read(path,offset,out)
        })();
        let result=self.finish(result);
        if result.is_err(){out.fill(0);}
        result
    }
}
