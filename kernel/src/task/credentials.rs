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
    assert!(!Credentials { uid: 0, gid: 0, effective: 0, inheritable: 0 }
        .allows(0, Capability::Shutdown));
};
