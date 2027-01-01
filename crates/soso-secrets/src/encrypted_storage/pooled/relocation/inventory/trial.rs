//! Primary trial and health admission. A selected trial is consumed,
//! even after response loss. No disk record reconstructs a launch
//! permit. The trusted kernel dispatcher must authenticate the boot
//! session and health policy and retain exclusive ownership.
use super::*;
use super::preparation::{ApplyEvidence,ForwardEvidence,PhysicalForward};
use soso_update_core::{sha256,txn::{bootrec::{BoundBootRecord,Decision},kernel_pair,TxnState}};

/// Volatile authority for exactly one trial. Not Clone, no public
/// constructor or deserializer. No execution is performed here.
#[must_use]
pub struct TrialPermit{
    trial:Trial,
    owner:[u8;32],
    profile:[u8;32],
}
impl TrialPermit{
    pub fn session(&self)->[u8;32]{self.trial.session}
}

/// Fresh firmware observations and independently authenticated boot
/// session identity. The session must come from the trusted boot
/// coordinator, not from disk or an arbitrary userspace argument.
pub struct Evidence<'a>{
    pub application:&'a ApplyEvidence<'a>,
    pub session:[u8;32],
    pub esp:[u8;32],
}

impl<N:NvDigest,S:Slots> Inventory<'_,N,S>{
    pub fn verified_trial<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,
        R:NvDigest,U:Slots,Q:NvDigest,V:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey,
        retention:&mut Retention<'_,R,U>,journals:&mut [&mut nv_checkpoint::Journal<'_,Q,V>;4],
        initials:[[u8;32];4],evidence:&Evidence<'_>,
        read_installed:impl FnMut(u64,&mut [u8])->Result<(),Error>,
        read_retained:impl FnMut(u64,&mut [u8])->Result<(),Error>)->Result<Trial,Error>{
        let mut gate=PhysicalForward{retention,journals,initials};
        self.verified_trial_with_evidence(reloc,pool,root,key,&mut gate,evidence,read_installed,read_retained)
    }

    pub fn verified_trial_multiplexed<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,
        R:NvDigest,U:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey,
        retention:&mut auxiliary::Auxiliary<'_,R,U>,evidence:&Evidence<'_>,
        read_installed:impl FnMut(u64,&mut [u8])->Result<(),Error>,
        read_retained:impl FnMut(u64,&mut [u8])->Result<(),Error>)->Result<Trial,Error>{
        self.verified_trial_with_evidence(reloc,pool,root,key,retention,evidence,read_installed,read_retained)
    }

    fn verified_trial_with_evidence<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey,
        retention:&mut impl ForwardEvidence,evidence:&Evidence<'_>,
        read_installed:impl FnMut(u64,&mut [u8])->Result<(),Error>,
        read_retained:impl FnMut(u64,&mut [u8])->Result<(),Error>)->Result<Trial,Error>{
        let result=(||{
            let history=self.current(pool)?;
            let e=history.pending().ok_or(Error::Authentication)?;
            if e.archive.is_some() || e.health.is_some() ||
                evidence.session==[0;32] || evidence.esp==[0;32]{return Err(Error::Authentication);}
            let apply=evidence.application;
            let bound=BoundBootRecord::pick(apply.boot).map_err(|_|Error::Authentication)?;
            if bound.decision().decision!=Decision::Probando{return Err(Error::Authentication);}
            let pair=kernel_pair::pick(apply.pair).map_err(|_|Error::Authentication)?;
            let (live,j)=self.observe_forward(reloc,pool,root,key,retention,apply,read_installed,read_retained,true)?;
            if j.estado!=TxnState::Probando{return Err(Error::Authentication);}
            let t=Trial{root:live,journal:sha256(&j.format()),
                decision:sha256(&bound.format().map_err(|_|Error::Authentication)?),
                pair:sha256(&pair.format_slot().map_err(|_|Error::Authentication)?),
                session:evidence.session,esp:evidence.esp};
            if e.trial.is_some_and(|old|old!=t) || self.current(pool)?!=history ||
                root.current()?!=live{return Err(Error::Authentication);}
            Ok(t)
        })();if result.is_err(){self.fenced=true;reloc.fenced=true;}result
    }

    /// This transition deliberately does NOT inherit publish_inner's
    /// usual idempotent success semantics. Only the first acknowledged
    /// CAS may return a permit. An uncertain or already consumed trial
    /// must never launch again.
    pub fn consume_trial<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,
        R:NvDigest,U:Slots,Q:NvDigest,V:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey,
        retention:&mut Retention<'_,R,U>,journals:&mut [&mut nv_checkpoint::Journal<'_,Q,V>;4],
        initials:[[u8;32];4],evidence:&Evidence<'_>,
        read_installed:impl FnMut(u64,&mut [u8])->Result<(),Error>,
        read_retained:impl FnMut(u64,&mut [u8])->Result<(),Error>,
        plan:TransitionPlan,authorized:[u8;32])->Result<TrialPermit,Error>{
        let mut gate=PhysicalForward{retention,journals,initials};
        self.consume_trial_with_evidence(reloc,pool,root,key,&mut gate,evidence,read_installed,read_retained,plan,authorized)
    }

    pub fn consume_trial_multiplexed<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,
        R:NvDigest,U:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey,
        retention:&mut auxiliary::Auxiliary<'_,R,U>,evidence:&Evidence<'_>,
        read_installed:impl FnMut(u64,&mut [u8])->Result<(),Error>,
        read_retained:impl FnMut(u64,&mut [u8])->Result<(),Error>,
        plan:TransitionPlan,authorized:[u8;32])->Result<TrialPermit,Error>{
        self.consume_trial_with_evidence(reloc,pool,root,key,retention,evidence,read_installed,read_retained,plan,authorized)
    }

    fn consume_trial_with_evidence<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey,
        retention:&mut impl ForwardEvidence,evidence:&Evidence<'_>,
        read_installed:impl FnMut(u64,&mut [u8])->Result<(),Error>,
        read_retained:impl FnMut(u64,&mut [u8])->Result<(),Error>,
        plan:TransitionPlan,authorized:[u8;32])->Result<TrialPermit,Error>{
        let result=(||{
            let history=self.current(pool)?;
            if history.pending().ok_or(Error::Authentication)?.trial.is_some(){
                return Err(Error::Authentication);
            }
            let t=self.verified_trial_with_evidence(reloc,pool,root,key,retention,evidence,read_installed,read_retained)?;
            if self.current(pool)?!=history{return Err(Error::Authentication);}
            let h=self.publish_inner(reloc,pool,root,key,Transition::ConsumeTrial(t),plan,authorized)?;
            if h.pending().and_then(|e|e.trial)!=Some(t){return Err(Error::Authentication);}
            Ok(TrialPermit{trial:t,owner:self.context.owner,profile:self.context.profile})
        })();if result.is_err(){self.fenced=true;reloc.fenced=true;}result
    }

    /// The external trusted health service must attest success of the
    /// actual launched trial under the selected session and policy.
    /// The independently approved transition commits both report and
    /// policy. This API does not infer health from a hash, a receipt,
    /// or the fact that the root and kernel are consistent.
    pub fn accredit_health<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,
        R:NvDigest,U:Slots,Q:NvDigest,V:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey,
        retention:&mut Retention<'_,R,U>,journals:&mut [&mut nv_checkpoint::Journal<'_,Q,V>;4],
        initials:[[u8;32];4],evidence:&Evidence<'_>,permit:TrialPermit,health:Health,
        read_installed:impl FnMut(u64,&mut [u8])->Result<(),Error>,
        read_retained:impl FnMut(u64,&mut [u8])->Result<(),Error>,
        plan:TransitionPlan,authorized:[u8;32])->Result<History,Error>{
        let mut gate=PhysicalForward{retention,journals,initials};
        self.accredit_health_with_evidence(reloc,pool,root,key,&mut gate,evidence,permit,health,read_installed,read_retained,plan,authorized)
    }

    pub fn accredit_health_multiplexed<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots,
        R:NvDigest,U:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey,
        retention:&mut auxiliary::Auxiliary<'_,R,U>,evidence:&Evidence<'_>,permit:TrialPermit,health:Health,
        read_installed:impl FnMut(u64,&mut [u8])->Result<(),Error>,
        read_retained:impl FnMut(u64,&mut [u8])->Result<(),Error>,
        plan:TransitionPlan,authorized:[u8;32])->Result<History,Error>{
        self.accredit_health_with_evidence(reloc,pool,root,key,retention,evidence,permit,health,read_installed,read_retained,plan,authorized)
    }

    fn accredit_health_with_evidence<P:EncryptedPool,A:RootAuthority,M:NvDigest,T:Slots>(
        &mut self,reloc:&mut Relocation<'_,M,T>,pool:&mut P,root:&mut A,key:&DataKey,
        retention:&mut impl ForwardEvidence,evidence:&Evidence<'_>,permit:TrialPermit,health:Health,
        read_installed:impl FnMut(u64,&mut [u8])->Result<(),Error>,
        read_retained:impl FnMut(u64,&mut [u8])->Result<(),Error>,
        plan:TransitionPlan,authorized:[u8;32])->Result<History,Error>{
        let result=(||{
            if permit.owner!=self.context.owner || permit.profile!=self.context.profile ||
                health.report==[0;32] || health.policy==[0;32]{return Err(Error::Authentication);}
            let t=self.verified_trial_with_evidence(reloc,pool,root,key,retention,evidence,read_installed,read_retained)?;
            let history=self.current(pool)?;
            let e=history.pending().ok_or(Error::Authentication)?;
            if t!=permit.trial || e.trial!=Some(t) || e.health.is_some(){
                return Err(Error::Authentication);
            }
            self.publish_inner(reloc,pool,root,key,Transition::AccreditHealth(health),plan,authorized)
        })();if result.is_err(){self.fenced=true;reloc.fenced=true;}result
    }
}
