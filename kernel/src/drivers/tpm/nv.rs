//! Experimental authenticated NV client. No boot path constructs it yet.
//! A trusted provisioning flow must pin the TPM definition and device,
//! hold a high-entropy authValue and exclusively own the transport.
//! No passwords, secret material or NV contents are logged.
use super::MmioFifo;
use hmac::{Hmac,Mac};
use sha2::{Digest,Sha256};
use soso_hw::tpm::{self,Error,nv::{self,NvPublic,session}};

fn sha256(bytes:&[u8])->[u8;32]{Sha256::digest(bytes).into()}
fn mac(key:&[u8;32],bytes:&[u8])->[u8;32]{
    let mut h=Hmac::<Sha256>::new_from_slice(key).expect("HMAC accepts a 32-byte key");
    h.update(bytes);
    h.finalize().into_bytes().into()
}
fn nonce()->Result<[u8;32],Error>{
    let mut bytes=[0;32];
    getrandom::getrandom(&mut bytes).map_err(|_|Error::Protocol)?;
    if bytes==[0;32]{return Err(Error::Protocol);}
    Ok(bytes)
}

/// Obtained independently from trusted provisioning, never learned
/// from the device under test. The secret is borrowed, not stored here.
pub(super) struct PinnedIndex<'a>{
    pub index:u32,
    pub name:[u8;34],
    pub attributes:u32,
    pub policy:&'a [u8],
}
pub(super) struct Client<'a>{
    io:&'a mut MmioFifo,
    crb:bool,
    fenced:bool,
}
impl<'a> Client<'a>{
    pub(super) fn new(io:&'a mut MmioFifo,crb:bool)->Self{
        Self{io,crb,fenced:false}
    }
    fn exchange(&mut self,command:&[u8],response:&mut [u8])->Result<usize,Error>{
        if self.fenced{return Err(Error::Protocol);}
        let result=if self.crb{
            tpm::crb::transmit(self.io,command,response,2_000_000,50_000)
        }else{
            tpm::transmit(self.io,command,response,2_000_000,50_000)
        };
        if result.is_err(){self.fenced=true;}
        result
    }
    fn public<'b>(&mut self,pin:&PinnedIndex<'_>,response:&'b mut [u8])
        ->Result<NvPublic<'b>,Error>{
        let command=nv::read_public_command(pin.index)?;
        let n=self.exchange(&command,response)?;
        let public=nv::parse_read_public(&response[..n],pin.index,sha256)?;
        nv::verify_definition(&public,&pin.name,pin.attributes,32,pin.policy)?;
        session::verify_extend_profile(&public)?;
        Ok(public)
    }
    fn start(&mut self)->Result<session::Session,Error>{
        let first=nonce()?;
        let command=session::start_hmac_session_command(first)?;
        let mut response=[0;64];
        let n=self.exchange(&command,&mut response)?;
        session::Session::from_start_response(&response[..n],first)
    }
    fn read_inner(&mut self,pin:&PinnedIndex<'_>,key:&[u8;32])->Result<[u8;32],Error>{
        if key==&[0;32]{return Err(Error::Protocol);}
        let mut area=[0;128];
        let public=self.public(pin,&mut area)?;
        let second=nonce()?;
        let session=self.start()?;
        let (command,pending)=session.prepare_read(&public,0,32,second,sha256,
            |bytes|mac(key,bytes))?;
        let mut response=[0;128];
        let n=self.exchange(&command,&mut response)?;
        let data=pending.finish(&response[..n],sha256,|bytes|mac(key,bytes))?;
        data.try_into().map_err(|_|Error::Protocol)
    }
    /// Read the authenticated digest of the pinned extend index.
    /// Any error fences this instance, including invalid session responses.
    pub(super) fn read(&mut self,pin:&PinnedIndex<'_>,key:&[u8;32])->Result<[u8;32],Error>{
        let result=self.read_inner(pin,key);
        if result.is_err(){self.fenced=true;}
        result
    }
    /// One exact transition. The caller must validate the signed quota
    /// successor and hold the exclusive maintenance lock BEFORE invoking.
    /// Never retries an extend; recovery must independently re-read the
    /// digest and match it to the old or staged authorized record.
    pub(super) fn extend(&mut self,pin:&PinnedIndex<'_>,key:&[u8;32],
        expected_old:[u8;32],commitment:[u8;32])->Result<[u8;32],Error>{
        let result=(||{
            if self.read(pin,key)?!=expected_old{return Err(Error::Protocol);}
            let mut area=[0;128];
            let public=self.public(pin,&mut area)?;
            let second=nonce()?;
            let session=self.start()?;
            let (command,pending)=session.prepare_extend(&public,commitment,second,
                sha256,|bytes|mac(key,bytes))?;
            let mut response=[0;128];
            let n=self.exchange(&command,&mut response)?;
            pending.finish(&response[..n],sha256,|bytes|mac(key,bytes))?;
            let expected=session::extended_digest(expected_old,commitment,sha256);
            let actual=self.read(pin,key)?;
            if actual!=expected{return Err(Error::Protocol);}
            Ok(actual)
        })();
        if result.is_err(){self.fenced=true;}
        result
    }
}


/// Bridge for the experimental quota anchor journal. The maintenance
/// owner must exclusively hold the authenticated client, pinned definition,
/// and separately recovered authValue for the whole transaction.
pub(super) struct QuotaNv<'a,'io,'pin> {
    client: &'a mut Client<'io>,
    pin: &'a PinnedIndex<'pin>,
    auth: &'a [u8;32],
}

impl<'a,'io,'pin> QuotaNv<'a,'io,'pin> {
    pub(super) fn new(client: &'a mut Client<'io>, pin: &'a PinnedIndex<'pin>,
        auth: &'a [u8;32]) -> Self
    {
        Self { client, pin, auth }
    }
}

impl sosofs::shared_policy::journal::authority::nv_extend::NvDigest for QuotaNv<'_,'_,'_> {
    fn read_authenticated(&mut self) -> Result<[u8;32], sosofs::FsError> {
        self.client.read(self.pin, self.auth).map_err(|_|sosofs::FsError::Io)
    }

    fn extend_once(&mut self, expected: [u8;32], commitment: [u8;32])
        -> Result<[u8;32], sosofs::FsError>
    {
        self.client.extend(self.pin, self.auth, expected, commitment)
            .map_err(|_|sosofs::FsError::Io)
    }
}
