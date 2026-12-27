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

const NV_EXTEND:u32=0x136;
const AUTHWRITE:u32=1<<2;
const WRITELOCKED:u32=1<<11;
const EXTEND:u32=0x40;

/// Only an initialized, non-orderly SHA-256 extend index is eligible.
/// This is a wire-level check, not proof of safe provisioning or ownership.
pub fn verify_extend_profile(public:&NvPublic<'_>)->Result<(),Error>{
    let required=AUTHREAD|AUTHWRITE|WRITTEN;
    // No alternate hierarchy/policy read or write authorization.
    // The independently provisioned random index authValue is required.
    let alternate=(1<<0)|(1<<1)|super::POLICYWRITE|(1<<16)|(1<<17)|(1<<19);
    let forbidden=READLOCKED|WRITELOCKED|super::ORDERLY|super::CLEAR_STCLEAR|alternate;
    if !index_ok(public.index) || public.name[..2]!=super::SHA256.to_be_bytes() ||
        public.data_size!=32 || public.attributes&super::TYPE_MASK!=EXTEND ||
        public.attributes&required!=required || public.attributes&forbidden!=0 {
        return Err(Error::Protocol);
    }
    Ok(())
}

impl Session {
    /// Prepare a single NV_Extend of a 32-byte transition commitment.
    /// No generic NV_Write: the index must have the EXTEND type and the
    /// caller must have verified its independently pinned definition.
    /// The caller must fence the device after ANY ambiguous result.
    pub fn prepare_extend(self,public:&NvPublic<'_>,commitment:[u8;32],
        caller_nonce:[u8;32],sha256:impl FnOnce(&[u8])->[u8;32],
        hmac:impl FnOnce(&[u8])->[u8;32])->Result<([u8;129],PendingExtend),Error>{
        verify_extend_profile(public)?;
        if caller_nonce==[0;32] || caller_nonce==self.start_nonce ||
            caller_nonce==self.tpm_nonce {return Err(Error::Protocol);}
        let mut params=[0;34];
        params[..2].copy_from_slice(&32u16.to_be_bytes());
        params[2..].copy_from_slice(&commitment);
        let mut cp=[0;106];
        cp[..4].copy_from_slice(&NV_EXTEND.to_be_bytes());
        cp[4..38].copy_from_slice(&public.name);
        cp[38..72].copy_from_slice(&public.name);
        cp[72..].copy_from_slice(&params);
        let mac=auth_mac(sha256(&cp),caller_nonce,self.tpm_nonce,hmac);
        let mut cmd=[0;129];
        header(&mut cmd,0x8002,NV_EXTEND);
        cmd[10..14].copy_from_slice(&public.index.to_be_bytes());
        cmd[14..18].copy_from_slice(&public.index.to_be_bytes());
        cmd[18..22].copy_from_slice(&73u32.to_be_bytes());
        cmd[22..26].copy_from_slice(&self.handle.to_be_bytes());
        cmd[26..28].copy_from_slice(&32u16.to_be_bytes());
        cmd[28..60].copy_from_slice(&caller_nonce);
        cmd[61..63].copy_from_slice(&32u16.to_be_bytes());
        cmd[63..95].copy_from_slice(&mac);
        cmd[95..].copy_from_slice(&params);
        Ok((cmd,PendingExtend{handle:self.handle,caller_nonce,old_tpm_nonce:self.tpm_nonce}))
    }
}

pub struct PendingExtend {
    handle:u32,
    caller_nonce:[u8;32],
    old_tpm_nonce:[u8;32],
}
impl PendingExtend {
    pub fn handle(&self)->u32{self.handle}
    /// Verify the success response, which has no response parameters.
    /// A valid response is not a substitute for reading the new NV digest.
    pub fn finish(self,response:&[u8],sha256:impl FnOnce(&[u8])->[u8;32],
        hmac:impl FnOnce(&[u8])->[u8;32])->Result<(),Error>{
        let mut body=success(response,0x8002)?;
        if u32be(&mut body)?!=0{return Err(Error::Protocol);}
        let nonce=blob(&mut body)?;
        let attrs=take(&mut body,1)?[0];
        let mac=blob(&mut body)?;
        if nonce.len()!=32 || nonce==[0;32] || nonce==self.old_tpm_nonce ||
            nonce==self.caller_nonce || attrs!=0 || mac.len()!=32 || !body.is_empty(){
            return Err(Error::Protocol);
        }
        let mut rp=[0;8];
        rp[4..].copy_from_slice(&NV_EXTEND.to_be_bytes());
        let expected=auth_mac(sha256(&rp),nonce.try_into().unwrap(),self.caller_nonce,hmac);
        if mac.iter().zip(expected).fold(0u8,|acc,(&a,b)|acc|(a^b))!=0{
            return Err(Error::Protocol);
        }
        Ok(())
    }
}

/// TPM extend semantics: H(old digest || data.buffer), without the TPM2B
/// length. The caller must authenticate the old and new values separately.
pub fn extended_digest(old:[u8;32],commitment:[u8;32],
    sha256:impl FnOnce(&[u8])->[u8;32])->[u8;32]{
    let mut input=[0;64];
    input[..32].copy_from_slice(&old);
    input[32..].copy_from_slice(&commitment);
    sha256(&input)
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

#[cfg(test)]
mod tests {
    use super::*;
    const INDEX:u32=0x01501234;
    const HANDLE:u32=0x02000001;
    fn start_response()->[u8;48] {
        let mut r=[0;48];
        header(&mut r,0x8001,0);
        r[10..14].copy_from_slice(&HANDLE.to_be_bytes());
        r[14..16].copy_from_slice(&32u16.to_be_bytes());
        r[16..].fill(2);
        r
    }
    fn public()->NvPublic<'static>{
        let mut name=[5;34];
        name[..2].copy_from_slice(&super::super::SHA256.to_be_bytes());
        NvPublic{index:INDEX,attributes:AUTHREAD|WRITTEN,policy:&[],data_size:8,name}
    }
    fn pending()->PendingRead{
        let s=Session::from_start_response(&start_response(),[1;32]).unwrap();
        let (cmd,pending)=s.prepare_read(&public(),0,8,[3;32],|cp|{
            assert_eq!(cp.len(),76);
            assert_eq!(&cp[..4],&NV_READ.to_be_bytes());
            assert_eq!(&cp[4..38],&public().name);
            assert_eq!(&cp[38..72],&public().name);
            assert_eq!(&cp[72..],&[0,8,0,0]);
            [6;32]
        },|msg|{
            assert_eq!(&msg[..32],&[6;32]);
            assert_eq!(&msg[32..64],&[3;32]);
            assert_eq!(&msg[64..96],&[2;32]);
            assert_eq!(msg[96],0);
            [7;32]
        }).unwrap();
        assert_eq!(&cmd[..10],&[0x80,2,0,0,0,99,0,0,1,0x4e]);
        assert_eq!(&cmd[18..28],&[0,0,0,73,2,0,0,1,0,32]);
        assert_eq!(&cmd[28..60],&[3;32]);
        assert_eq!(&cmd[60..63],&[0,0,32]);
        assert_eq!(&cmd[63..95],&[7;32]);
        assert_eq!(&cmd[95..],&[0,8,0,0]);
        pending
    }
    fn response()->[u8;93]{
        let mut r=[0;93];
        header(&mut r,0x8002,0);
        r[10..14].copy_from_slice(&10u32.to_be_bytes());
        r[14..16].copy_from_slice(&8u16.to_be_bytes());
        r[16..24].copy_from_slice(&42u64.to_be_bytes());
        r[24..26].copy_from_slice(&32u16.to_be_bytes());
        r[26..58].fill(4);
        r[59..61].copy_from_slice(&32u16.to_be_bytes());
        r[61..].fill(8);
        r
    }
    fn extend_public()->NvPublic<'static>{
        let mut p=public();
        p.attributes|=AUTHWRITE|EXTEND;
        p.data_size=32;
        p
    }
    fn pending_extend()->PendingExtend{
        let s=Session::from_start_response(&start_response(),[1;32]).unwrap();
        let p=extend_public();
        let (cmd,pending)=s.prepare_extend(&p,[0x42;32],[3;32],|cp|{
            assert_eq!(cp.len(),106);
            assert_eq!(&cp[..4],&NV_EXTEND.to_be_bytes());
            assert_eq!(&cp[4..38],&p.name);
            assert_eq!(&cp[38..72],&p.name);
            assert_eq!(&cp[72..74],&[0,32]);
            assert_eq!(&cp[74..],&[0x42;32]);
            [6;32]
        },|message|{
            assert_eq!(&message[..32],&[6;32]);
            assert_eq!(&message[32..64],&[3;32]);
            assert_eq!(&message[64..96],&[2;32]);
            assert_eq!(message[96],0);
            [7;32]
        }).unwrap();
        assert_eq!(&cmd[..10],&[0x80,2,0,0,0,129,0,0,1,0x36]);
        assert_eq!(&cmd[18..28],&[0,0,0,73,2,0,0,1,0,32]);
        assert_eq!(&cmd[63..95],&[7;32]);
        assert_eq!(&cmd[95..97],&[0,32]);
        assert_eq!(&cmd[97..],&[0x42;32]);
        pending
    }
    #[test]
    fn nv_extend_checks_profile_and_authenticated_empty_response(){
        for flag in [READLOCKED,WRITELOCKED,super::super::ORDERLY,super::super::CLEAR_STCLEAR] {
            let mut p=extend_public();
            p.attributes|=flag;
            assert!(verify_extend_profile(&p).is_err());
        }
        let mut p=extend_public();
        p.attributes&=!AUTHWRITE;
        assert!(verify_extend_profile(&p).is_err());
        assert!(verify_extend_profile(&public()).is_err());
        let mut r=[0;83];
        header(&mut r,0x8002,0);
        r[14..16].copy_from_slice(&32u16.to_be_bytes());
        r[16..48].fill(4);
        r[49..51].copy_from_slice(&32u16.to_be_bytes());
        r[51..].fill(8);
        assert_eq!(pending_extend().finish(&r,|rp|{
            assert_eq!(rp,&[0,0,0,0,0,0,1,0x36]);
            [9;32]
        },|message|{
            assert_eq!(&message[..32],&[9;32]);
            assert_eq!(&message[32..64],&[4;32]);
            assert_eq!(&message[64..96],&[3;32]);
            assert_eq!(message[96],0);
            [8;32]
        }),Ok(()));
        for n in 0..r.len(){
            assert!(pending_extend().finish(&r[..n],|_|[9;32],|_|[8;32]).is_err());
        }
        r[82]^=1;
        assert!(pending_extend().finish(&r,|_|[9;32],|_|[8;32]).is_err());
        assert_eq!(extended_digest([1;32],[2;32],|bytes|{
            assert_eq!(&bytes[..32],&[1;32]);
            assert_eq!(&bytes[32..],&[2;32]);
            [3;32]
        }),[3;32]);
    }

    #[test]
    fn session_wire_and_nonce_checks(){
        let cmd=start_hmac_session_command([1;32]).unwrap();
        assert_eq!(&cmd[..20],&[0x80,1,0,0,0,59,0,0,1,0x76,
            0x40,0,0,7,0x40,0,0,7,0,32]);
        assert_eq!(&cmd[52..],&[0,0,0,0,0x10,0,0x0b]);
        assert!(start_hmac_session_command([0;32]).is_err());
        let r=start_response();
        for n in 0..r.len(){assert!(Session::from_start_response(&r[..n],[1;32]).is_err());}
        let s=Session::from_start_response(&r,[1;32]).unwrap();
        assert_eq!(s.handle(),HANDLE);
        assert!(s.prepare_read(&public(),0,8,[1;32],|_|[0;32],|_|[0;32]).is_err());
        assert_eq!(flush_session_command(HANDLE).unwrap(),
            [0x80,1,0,0,0,14,0,0,1,0x65,2,0,0,1]);
        assert!(flush_session_command(INDEX).is_err());
    }
    #[test]
    fn authenticated_response_checks_parameters_nonces_and_mac(){
        let r=response();
        let data=pending().finish(&r,|rp|{
            assert_eq!(&rp[..8],&[0,0,0,0,0,0,1,0x4e]);
            assert_eq!(&rp[8..],&r[14..24]);
            [9;32]
        },|msg|{
            assert_eq!(&msg[..32],&[9;32]);
            assert_eq!(&msg[32..64],&[4;32]);
            assert_eq!(&msg[64..96],&[3;32]);
            assert_eq!(msg[96],0);
            [8;32]
        }).unwrap();
        assert_eq!(data,&42u64.to_be_bytes());
        for n in 0..r.len(){
            assert!(pending().finish(&r[..n],|_|[9;32],|_|[8;32]).is_err());
        }
        let mut bad=r;
        bad[92]^=1;
        assert!(pending().finish(&bad,|_|[9;32],|_|[8;32]).is_err());
        let mut bad=r;
        bad[26..58].fill(2);
        assert!(pending().finish(&bad,|_|[9;32],|_|[8;32]).is_err());
        let mut bad=r;
        bad[58]=1;
        assert!(pending().finish(&bad,|_|[9;32],|_|[8;32]).is_err());
        let mut bad=r;
        bad[23]^=1;
        assert!(pending().finish(&bad,|rp|if rp[17]==42{[9;32]}else{[0;32]},
            |msg|if msg[0]==9{[8;32]}else{[0;32]}).is_err());
    }
}
