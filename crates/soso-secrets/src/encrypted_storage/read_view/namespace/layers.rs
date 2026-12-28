//! Immutable ordered union of independently verified catalog scopes.
//! Higher names shadow lower names; directories merge only across
//! consecutive directory entries. Authenticated whiteouts cut lower layers.
//! Only a genuine missing entry permits searching a lower layer.
use super::*;

pub const MAX_LAYERS:usize=8;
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
        if self.layers.len()>=MAX_LAYERS{return Err(ViewError::Limit);}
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
    fn list(&mut self,path:&str,limit:usize)->Result<Vec<String>>{
        let entries=self.directory_entries(path,limit)?;
        Ok(entries.into_iter().filter_map(|(name,hidden)|(!hidden).then_some(name)).collect())
    }
    fn directory_entries(&mut self,path:&str,limit:usize)->Result<Vec<(String,bool)>>{
        let result=(||{
            if limit>MAX_DIR_ENTRIES{return Err(ViewError::Limit);}
            let (stat,active)=self.resolve(path)?;
            if stat.file_type!=layout::FT_DIR{return Err(ViewError::NotDirectory);}
            let mut names=BTreeMap::new();
            for i in active{
                for (name,hidden) in self.layers[i].directory_entries(path,MAX_DIR_ENTRIES)?{
                    if name==RESERVED{return Err(ViewError::InvalidPath);}
                    names.entry(name).or_insert(hidden);
                    if names.len()>MAX_DIR_ENTRIES{return Err(ViewError::Limit);}
                }
            }
            if names.values().filter(|&&hidden|!hidden).count()>limit{return Err(ViewError::Limit);}
            Ok(names.into_iter().collect())
        })();
        self.finish(result)
    }
    fn read(&mut self,path:&str,offset:u64,out:&mut [u8])->Result<usize>{
        out.fill(0);
        let result=(||{
            if out.len()>MAX_READ_BYTES{return Err(ViewError::Limit);}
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
