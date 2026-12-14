//! Kernel-owned identity and host capability policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Capability {
    ContainerAdmin, Gpu, Audio, DisplayInput, Wifi, DiskRead, DiskWrite,
    SystemUpdate, Shutdown, ModelStore, NetAdmin, LogRead, LogWrite,
    Telemetry, UserAdmin, ProcessAdmin, FsMount, SecurityAdmin,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Credentials {
    uid: u32,
    gid: u32,
    effective: u64,
    inheritable: u64,
}

impl Credentials {
    const ALL: u64 = (1 << (Capability::SecurityAdmin as u8 + 1)) - 1;
    pub(super) const fn boot() -> Self {
        Self { uid: 0, gid: 0, effective: Self::ALL, inheritable: Self::ALL }
    }
    pub(super) const fn confined(self) -> Self {
        Self { effective: 0, inheritable: 0, ..self }
    }
    pub(super) const fn child(self) -> Self {
        Self { effective: self.effective & self.inheritable, ..self }
    }
    /// Issue a strictly bounded, non-inheritable grant. Only a host security
    /// administrator may delegate, and only authority it already possesses.
    /// The caller must separately authenticate and authorize the recipient.
    pub(super) const fn delegate(self, issuer_namespace: u64, recipient: Self,
        recipient_namespace: u64, requested: u64) -> Option<Self> {
        if !self.allows(issuer_namespace, Capability::SecurityAdmin)
            || recipient_namespace != 0 || requested == 0
            || requested & !Self::ALL != 0
            || requested & !self.effective != 0
            || requested & (1 << Capability::SecurityAdmin as u8) != 0 {
            return None;
        }
        // Replace rather than accumulate authority; preserve identity.
        Some(Self { effective: requested, inheritable: 0, ..recipient })
    }

    /// Irreversible local attenuation: also remove authority from inheritance.
    pub(super) const fn revoke(self, mask: u64) -> Self {
        Self { effective: self.effective & !mask, inheritable: self.inheritable & !mask, ..self }
    }

    pub const fn uid(self) -> u32 { self.uid }
    pub const fn gid(self) -> u32 { self.gid }
    pub const fn allows(self, namespace: u64, cap: Capability) -> bool {
        namespace == 0 && self.effective & (1u64 << cap as u8) != 0
    }
}

// These assertions compile in the kernel build, independent of a test harness.
const _: () = {
    let boot = Credentials::boot();
    assert!(boot.allows(0, Capability::ContainerAdmin));
    assert!(!boot.allows(1, Capability::ContainerAdmin));
    assert!(!boot.confined().allows(0, Capability::ContainerAdmin));
    let limited = Credentials {
        uid: 1000, gid: 1000,
        effective: 1 << Capability::SystemUpdate as u8,
        inheritable: 0,
    };
    assert!(limited.allows(0, Capability::SystemUpdate));
    assert!(!limited.allows(0, Capability::DiskWrite));
    assert!(!limited.allows(0, Capability::ContainerAdmin));
    assert!(!limited.child().allows(0, Capability::SystemUpdate));
    assert!(!limited.allows(1, Capability::SystemUpdate));
    let ordinary = Credentials { uid: 1000, gid: 1000, effective: 0, inheritable: 0 };
    assert!(!ordinary.allows(0, Capability::Shutdown));
    let update = 1 << Capability::SystemUpdate as u8;
    let grant = match boot.delegate(0, ordinary, 0, update) {
        Some(g) => g, None => panic!("authorized delegation rejected"),
    };
    assert!(grant.uid() == 1000 && grant.gid() == 1000);
    assert!(grant.allows(0, Capability::SystemUpdate));
    assert!(!grant.allows(0, Capability::Shutdown));
    assert!(!grant.child().allows(0, Capability::SystemUpdate));
    assert!(!grant.revoke(update).allows(0, Capability::SystemUpdate));
    assert!(!boot.revoke(update).child().allows(0, Capability::SystemUpdate));
    assert!(boot.delegate(1, ordinary, 0, update).is_none());
    assert!(boot.delegate(0, ordinary, 1, update).is_none());
    assert!(ordinary.delegate(0, ordinary, 0, update).is_none());
    assert!(boot.revoke(update).delegate(0, ordinary, 0, update).is_none());
    assert!(boot.delegate(0, ordinary, 0, 1 << Capability::SecurityAdmin as u8).is_none());
    assert!(boot.delegate(0, ordinary, 0, 1 << 63).is_none());
    assert!(boot.delegate(0, ordinary, 0, 0).is_none());
    assert!(!Credentials { uid: 0, gid: 0, effective: 0, inheritable: 0 }
        .allows(0, Capability::Shutdown));
};
