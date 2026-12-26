//! Single-use SHA-256 HMAC sessions for authenticated NV reads.
//! Unbound, unsalted, no parameter encryption: the HMAC key is the
//! provisioned high-entropy authValue, held by the trusted caller.
//! No secrets are put on the wire or retained in these structures.
//! A trusted RNG, TPM identity/provisioning and exclusive transport
//! ownership are required; this is not yet a complete trust backend.
use super::{NvPublic,Error,header,success,take,u32be,blob,NV_READ,
    AUTHREAD,WRITTEN,READLOCKED,MAX_READ,index_ok};

const RH_NULL:u32=0x40000007;
const START_AUTH_SESSION:u32=0x176;
const FLUSH_CONTEXT:u32=0x165;
const ALG_NULL:u16=0x0010;

pub fn start_hmac_session_command(nonce_caller:[u8;32])->Result<[u8;59],Error>{
    if nonce_caller==[0;32]{return Err(Error::Malformed);}
    let mut cmd=[0;59];
    header(&mut cmd,0x8001,START_AUTH_SESSION);
    cmd[10..14].copy_from_slice(&RH_NULL.to_be_bytes());
    cmd[14..18].copy_from_slice(&RH_NULL.to_be_bytes());
    cmd[18..20].copy_from_slice(&32u16.to_be_bytes());
    cmd[20..52].copy_from_slice(&nonce_caller);
    // encryptedSalt size=0, TPM_SE_HMAC=0, symmetric=TPM_ALG_NULL.
    cmd[55..57].copy_from_slice(&ALG_NULL.to_be_bytes());
    cmd[57..59].copy_from_slice(&super::SHA256.to_be_bytes());
    Ok(cmd)
}

pub struct Session {
    handle:u32,
    start_nonce:[u8;32],
    tpm_nonce:[u8;32],
}
impl Session {
    /// The caller must pass the exact nonce used for StartAuthSession.
    /// On parse/transport errors, do not trust a recovered handle blindly.
    pub fn from_start_response(response:&[u8],start_nonce:[u8;32])->Result<Self,Error>{
        if start_nonce==[0;32]{return Err(Error::Malformed);}
        let mut body=success(response,0x8001)?;
        let handle=u32be(&mut body)?;
        let nonce=blob(&mut body)?;
        if handle>>24!=2 || nonce.len()!=32 || !body.is_empty() ||
            nonce==[0;32] || nonce==start_nonce {
            return Err(Error::Protocol);
        }
        Ok(Self{handle,start_nonce,tpm_nonce:nonce.try_into().unwrap()})
    }
    pub fn handle(&self)->u32{self.handle}

    /// Consume the session. Supply a fresh CSPRNG nonce and a trusted
    /// HMAC-SHA256 callback keyed by the index's random authValue.
    /// Verify the public definition against the provisioned Name first.
    /// ContinueSession=0: never reuse this session, even on command error.
    pub fn prepare_read(self,public:&NvPublic<'_>,offset:u16,size:u16,
        caller_nonce:[u8;32],sha256:impl FnOnce(&[u8])->[u8;32],
        hmac:impl FnOnce(&[u8])->[u8;32])->Result<([u8;99],PendingRead),Error>{
        if !index_ok(public.index) || public.attributes&AUTHREAD==0 ||
            public.attributes&WRITTEN==0 || public.attributes&READLOCKED!=0 ||
            size==0 || usize::from(size)>MAX_READ ||
            offset.checked_add(size).is_none_or(|end|end>public.data_size) ||
            caller_nonce==[0;32] || caller_nonce==self.start_nonce ||
            caller_nonce==self.tpm_nonce {
            return Err(Error::Protocol);
        }
        let mut params=[0;4];
        params[..2].copy_from_slice(&size.to_be_bytes());
        params[2..].copy_from_slice(&offset.to_be_bytes());
        // cpHash = H(commandCode || Name(authHandle) || Name(nvIndex) || parameters).
        // Both handles refer to the index; both raw Names appear without size prefixes.
        let mut cp=[0;76];
        cp[..4].copy_from_slice(&NV_READ.to_be_bytes());
        cp[4..38].copy_from_slice(&public.name);
        cp[38..72].copy_from_slice(&public.name);
        cp[72..].copy_from_slice(&params);
        let mac=auth_mac(sha256(&cp),caller_nonce,self.tpm_nonce,hmac);
        let mut cmd=[0;99];
        header(&mut cmd,0x8002,NV_READ);
        cmd[10..14].copy_from_slice(&public.index.to_be_bytes());
        cmd[14..18].copy_from_slice(&public.index.to_be_bytes());
        cmd[18..22].copy_from_slice(&73u32.to_be_bytes());
        cmd[22..26].copy_from_slice(&self.handle.to_be_bytes());
        cmd[26..28].copy_from_slice(&32u16.to_be_bytes());
        cmd[28..60].copy_from_slice(&caller_nonce);
        // Attributes=0: no encryption, audit or continuation.
        cmd[61..63].copy_from_slice(&32u16.to_be_bytes());
        cmd[63..95].copy_from_slice(&mac);
        cmd[95..].copy_from_slice(&params);
        Ok((cmd,PendingRead{handle:self.handle,size,caller_nonce,old_tpm_nonce:self.tpm_nonce}))
    }
}

fn auth_mac(hash:[u8;32],newer:[u8;32],older:[u8;32],
    hmac:impl FnOnce(&[u8])->[u8;32])->[u8;32]{
    let mut message=[0;97];
    message[..32].copy_from_slice(&hash);
    message[32..64].copy_from_slice(&newer);
    message[64..96].copy_from_slice(&older);
    // Last byte is the single session attributes byte (zero).
    hmac(&message)
}

pub struct PendingRead {
    handle:u32,
    size:u16,
    caller_nonce:[u8;32],
    old_tpm_nonce:[u8;32],
}
impl PendingRead {
    pub fn handle(&self)->u32{self.handle}

    /// Authenticate the exact response parameters before exposing the
    /// bytes. Response HMAC uses the new TPM nonce followed by caller nonce.
    /// A TPM error or malformed response never authenticates data.
    pub fn finish<'a>(self,response:&'a [u8],
        sha256:impl FnOnce(&[u8])->[u8;32],
        hmac:impl FnOnce(&[u8])->[u8;32])->Result<&'a [u8],Error>{
        let mut body=success(response,0x8002)?;
        let len=u32be(&mut body)? as usize;
        if len!=2+usize::from(self.size){return Err(Error::Protocol);}
        let params=take(&mut body,len)?;
        let mut data_params=params;
        let data=blob(&mut data_params)?;
        if data.len()!=usize::from(self.size) || !data_params.is_empty(){return Err(Error::Protocol);}
        let nonce=blob(&mut body)?;
        let attrs=take(&mut body,1)?[0];
        let mac=blob(&mut body)?;
        if nonce.len()!=32 || nonce==[0;32] || nonce==self.old_tpm_nonce ||
            nonce==self.caller_nonce || attrs!=0 || mac.len()!=32 || !body.is_empty(){
            return Err(Error::Protocol);
        }
        // rpHash = H(TPM_RC_SUCCESS || commandCode || response parameters).
        let mut rp=[0;8+2+MAX_READ];
        rp[4..8].copy_from_slice(&NV_READ.to_be_bytes());
        rp[8..8+len].copy_from_slice(params);
        let expected=auth_mac(sha256(&rp[..8+len]),nonce.try_into().unwrap(),
            self.caller_nonce,hmac);
        // Compare all bytes; never return unauthenticated data.
        let difference=mac.iter().zip(expected).fold(0u8,|acc,(&a,b)|acc|(a^b));
        if difference!=0{return Err(Error::Protocol);}
        Ok(data)
    }
}

/// Explicit cleanup of an HMAC session after an error, not a command
/// retry. The caller must know the handle belongs to its own session.
pub fn flush_session_command(handle:u32)->Result<[u8;14],Error>{
    if handle>>24!=2{return Err(Error::Malformed);}
    let mut cmd=[0;14];
    header(&mut cmd,0x8001,FLUSH_CONTEXT);
    cmd[10..].copy_from_slice(&handle.to_be_bytes());
    Ok(cmd)
}
