//! Kernel-owned identity and host capability policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Capability {
    ContainerAdmin, Gpu, Audio, DisplayInput, Wifi, DiskRead, DiskWrite,
    SystemUpdate, Shutdown, ModelStore, NetAdmin, LogRead, LogWrite,
    Telemetry, UserAdmin, ProcessAdmin, FsMount, SecurityAdmin,
}

/// A resource identifier is kernel-issued and includes a generation so that
/// reuse of a numeric slot does not transfer authorization to a new object.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct ResourceId {
    pub(super) kind: u32,
    pub(super) slot: u64,
    pub(super) generation: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Scope {
    Global,
    Resource(ResourceId),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Credentials {
    uid: u32,
    gid: u32,
    groups: [u32; 16],
    group_count: u8,
    effective: u64,
    inheritable: u64,
    scope: Scope,
    restrictions: u64,
}

impl Credentials {
    const ALL: u64 = (1 << (Capability::SecurityAdmin as u8 + 1)) - 1;
    pub(super) const fn valid_mask(mask: u64) -> bool { mask & !Self::ALL == 0 }
    pub(super) const fn restrict(self, mask: u64) -> Self {
        Self { restrictions: self.restrictions | mask, ..self }
    }
    pub(super) const fn syscall_restricted(self, linux: bool, nr: u64) -> bool {
        use soso_abi as abi;
        if linux {
            // Linux networking is not implemented by the confined ABI today;
            // preserve the same policy for future socket admission handlers.
            return (self.restrictions & abi::RESTRICT_NEW_TASKS != 0
                && matches!(nr, 56 | 57 | 58 | 435))
                || (self.restrictions & abi::RESTRICT_NETWORK_ADMISSION != 0
                && matches!(nr, 41 | 42 | 43 | 49 | 50 | 53 | 288));
        }
        (self.restrictions & abi::RESTRICT_NEW_TASKS != 0
            && matches!(nr, abi::SYS_SPAWN | abi::SYS_SPAWN_IO | abi::SYS_THREAD_SPAWN))
            || (self.restrictions & abi::RESTRICT_NETWORK_ADMISSION != 0
            && matches!(nr, abi::SYS_TCP_CONNECT | abi::SYS_TCP_LISTEN | abi::SYS_TCP_ACCEPT
                | abi::SYS_UDP_BIND | abi::SYS_DNS_RESOLVE | abi::SYS_PING))
    }
    pub(super) const fn boot() -> Self {
        Self { uid: 0, gid: 0, groups: [0; 16], group_count: 0, effective: Self::ALL, inheritable: Self::ALL, scope: Scope::Global, restrictions: 0 }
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
        Some(Self { effective: requested, inheritable: 0, scope: Scope::Global, ..recipient })
    }

    /// Whether a child already receives all of `mask` by plain inheritance, so
    /// that asking for it is not an elevation.
    pub(super) const fn child_covers(self, mask: u64) -> bool {
        matches!(self.scope, Scope::Global) && self.child().effective & mask == mask
    }

    /// A resource grant cannot authorize a global operation. The eventual
    /// syscall must obtain the resource identity from the kernel object,
    /// never directly from untrusted arguments.
    pub(super) const fn delegate_resource(self, issuer_namespace: u64,
        recipient: Self, recipient_namespace: u64, cap: Capability,
        resource: ResourceId) -> Option<Self> {
        if resource.generation == 0 { return None; }
        match self.delegate(issuer_namespace, recipient, recipient_namespace, 1 << cap as u8) {
            Some(grant) => Some(Self { scope: Scope::Resource(resource), ..grant }),
            None => None,
        }
    }

    pub(super) const fn allows_resource(self, namespace: u64, cap: Capability,
        resource: ResourceId) -> bool {
        if namespace != 0 || self.effective & (1u64 << cap as u8) == 0
            || resource.generation == 0 { return false; }
        match self.scope {
            Scope::Global => true,
            Scope::Resource(r) => r.kind == resource.kind && r.slot == resource.slot
                && r.generation == resource.generation,
        }
    }

    /// Irreversible local attenuation: also remove authority from inheritance.
    pub(super) const fn revoke(self, mask: u64) -> Self {
        Self { effective: self.effective & !mask, inheritable: self.inheritable & !mask, ..self }
    }

    /// Construct a non-privileged identity from a trusted account record.
    /// No account lookup or authentication is performed by this constructor.
    pub(super) const fn ordinary(uid: u32, gid: u32, groups: &[u32]) -> Option<Self> {
        if groups.len() > 16 || uid == u32::MAX || gid == u32::MAX { return None; }
        let mut stored = [0; 16];
        let mut i = 0;
        while i < groups.len() {
            if groups[i] == u32::MAX || groups[i] == gid { return None; }
            let mut j = 0;
            while j < i {
                if stored[j] == groups[i] { return None; }
                j += 1;
            }
            stored[i] = groups[i];
            i += 1;
        }
        Some(Self { uid, gid, groups: stored, group_count: groups.len() as u8,
            effective: 0, inheritable: 0, scope: Scope::Global, restrictions: 0 })
    }

    pub const fn in_group(self, gid: u32) -> bool {
        if self.gid == gid { return true; }
        let mut i = 0;
        while i < self.group_count as usize {
            if self.groups[i] == gid { return true; }
            i += 1;
        }
        false
    }

    /// Borrow kernel-owned supplementary groups; callers cannot fabricate
    /// effective filesystem identities from syscall arguments.
    pub fn filesystem_identity(&self) -> sosofs::permissions::Identity<'_> {
        sosofs::permissions::Identity { uid: self.uid, gid: self.gid,
            groups: &self.groups[..self.group_count as usize] }
    }

    pub const fn uid(self) -> u32 { self.uid }
    pub const fn gid(self) -> u32 { self.gid }
    pub const fn allows(self, namespace: u64, cap: Capability) -> bool {
        namespace == 0 && matches!(self.scope, Scope::Global) && self.effective & (1u64 << cap as u8) != 0
    }
}

// These assertions compile in the kernel build, independent of a test harness.
const _: () = {
    assert!(soso_abi::CAP_CONTAINER_ADMIN == 1u64 << Capability::ContainerAdmin as u8);
    assert!(soso_abi::CAP_GPU == 1u64 << Capability::Gpu as u8);
    assert!(soso_abi::CAP_AUDIO == 1u64 << Capability::Audio as u8);
    assert!(soso_abi::CAP_DISPLAY_INPUT == 1u64 << Capability::DisplayInput as u8);
    assert!(soso_abi::CAP_WIFI == 1u64 << Capability::Wifi as u8);
    assert!(soso_abi::CAP_DISK_READ == 1u64 << Capability::DiskRead as u8);
    assert!(soso_abi::CAP_DISK_WRITE == 1u64 << Capability::DiskWrite as u8);
    assert!(soso_abi::CAP_SYSTEM_UPDATE == 1u64 << Capability::SystemUpdate as u8);
    assert!(soso_abi::CAP_SHUTDOWN == 1u64 << Capability::Shutdown as u8);
    assert!(soso_abi::CAP_MODEL_STORE == 1u64 << Capability::ModelStore as u8);
    assert!(soso_abi::CAP_NET_ADMIN == 1u64 << Capability::NetAdmin as u8);
    assert!(soso_abi::CAP_LOG_READ == 1u64 << Capability::LogRead as u8);
    assert!(soso_abi::CAP_LOG_WRITE == 1u64 << Capability::LogWrite as u8);
    assert!(soso_abi::CAP_TELEMETRY == 1u64 << Capability::Telemetry as u8);
    assert!(soso_abi::CAP_USER_ADMIN == 1u64 << Capability::UserAdmin as u8);
    assert!(soso_abi::CAP_PROCESS_ADMIN == 1u64 << Capability::ProcessAdmin as u8);
    assert!(soso_abi::CAP_FS_MOUNT == 1u64 << Capability::FsMount as u8);
    assert!(soso_abi::CAP_SECURITY_ADMIN == 1u64 << Capability::SecurityAdmin as u8);
    assert!(Credentials::ALL == soso_abi::CAP_ALL);
    assert!(!Credentials::valid_mask(1 << 63));
    let boot = Credentials::boot();
    let restricted = boot.restrict(soso_abi::RESTRICT_NEW_TASKS);
    assert!(restricted.syscall_restricted(false, soso_abi::SYS_SPAWN));
    assert!(restricted.child().syscall_restricted(true, 56));
    assert!(restricted.confined().syscall_restricted(true, 57));
    assert!(!restricted.syscall_restricted(false, soso_abi::SYS_READ));
    assert!(restricted.restrict(0).syscall_restricted(false, soso_abi::SYS_SPAWN));
    assert!(restricted.restrict(soso_abi::RESTRICT_NETWORK_ADMISSION)
        .syscall_restricted(false, soso_abi::SYS_TCP_CONNECT));
    assert!(boot.allows(0, Capability::ContainerAdmin));
    assert!(!boot.allows(1, Capability::ContainerAdmin));
    assert!(!boot.confined().allows(0, Capability::ContainerAdmin));
    let limited = Credentials {
        uid: 1000, gid: 1000,
        groups: [0; 16],
        group_count: 0,
        effective: 1 << Capability::SystemUpdate as u8,
        inheritable: 0,
        scope: Scope::Global,
        restrictions: 0,
    };
    assert!(limited.allows(0, Capability::SystemUpdate));
    assert!(!limited.allows(0, Capability::DiskWrite));
    assert!(!limited.allows(0, Capability::ContainerAdmin));
    assert!(!limited.child().allows(0, Capability::SystemUpdate));
    assert!(!limited.allows(1, Capability::SystemUpdate));
    let ordinary = Credentials { uid: 1000, gid: 1000, groups: [0; 16], group_count: 0, effective: 0, inheritable: 0, scope: Scope::Global, restrictions: 0 };
    assert!(!ordinary.allows(0, Capability::Shutdown));
    let account = match Credentials::ordinary(1000, 100, &[20, 30]) {
        Some(c) => c, None => panic!("valid groups rejected"),
    };
    assert!(account.in_group(100) && account.in_group(20) && account.in_group(30));
    assert!(!account.in_group(0) && !account.in_group(40));
    assert!(account.child().in_group(20));
    assert!(!account.allows(0, Capability::UserAdmin));
    assert!(Credentials::ordinary(1, 1, &[2, 2]).is_none());
    assert!(Credentials::ordinary(1, 1, &[1]).is_none());
    assert!(Credentials::ordinary(1, 1, &[2; 17]).is_none());
    assert!(Credentials::ordinary(u32::MAX, 1, &[]).is_none());
    assert!(Credentials::ordinary(1, u32::MAX, &[]).is_none());
    assert!(Credentials::ordinary(1, 1, &[u32::MAX]).is_none());
    let update = 1 << Capability::SystemUpdate as u8;
    let grant = match boot.delegate(0, ordinary, 0, update) {
        Some(g) => g, None => panic!("authorized delegation rejected"),
    };
    assert!(grant.uid() == 1000 && grant.gid() == 1000);
    assert!(grant.allows(0, Capability::SystemUpdate));
    assert!(!grant.allows(0, Capability::Shutdown));
    // The pinned desktop probe gets only display/input, never a general
    // hardware or administrator grant. A spawned or exec-replaced image
    // uses child() and cannot recover that bit.
    let display = match boot.delegate(0, ordinary, 0, soso_abi::CAP_DISPLAY_INPUT) {
        Some(g) => g, None => panic!("desktop delegation rejected"),
    };
    assert!(display.allows(0, Capability::DisplayInput));
    assert!(!display.allows(0, Capability::Gpu));
    assert!(!display.allows(0, Capability::Audio));
    assert!(!display.allows(0, Capability::DiskRead));
    assert!(!display.allows(0, Capability::DiskWrite));
    assert!(!display.allows(0, Capability::SecurityAdmin));
    assert!(!display.allows(0, Capability::ProcessAdmin));
    assert!(!display.allows(1, Capability::DisplayInput));
    assert!(!display.child().allows(0, Capability::DisplayInput));
    // Asking for what is inherited anyway is no elevation; a grant is never
    // inherited, so its holder still has to go through the policy.
    assert!(boot.child_covers(soso_abi::CAP_GPU | soso_abi::CAP_TELEMETRY));
    assert!(!ordinary.child_covers(soso_abi::CAP_GPU));
    assert!(!display.child_covers(soso_abi::CAP_DISPLAY_INPUT));
    assert!(!boot.revoke(soso_abi::CAP_GPU).child_covers(soso_abi::CAP_GPU | soso_abi::CAP_TELEMETRY));
    assert!(!display.confined().allows(0, Capability::DisplayInput));
    let resource = ResourceId { kind: 1, slot: 7, generation: 1 };
    let other = ResourceId { slot: 8, ..resource };
    let reused = ResourceId { generation: 2, ..resource };
    let wrong_kind = ResourceId { kind: 2, ..resource };
    let invalid = ResourceId { generation: 0, ..resource };
    let scoped = match boot.delegate_resource(0, ordinary, 0, Capability::ContainerAdmin, resource) {
        Some(g) => g, None => panic!("resource delegation rejected"),
    };
    assert!(scoped.allows_resource(0, Capability::ContainerAdmin, resource));
    assert!(!scoped.allows(0, Capability::ContainerAdmin));
    assert!(!scoped.allows_resource(0, Capability::ContainerAdmin, other));
    assert!(!scoped.allows_resource(0, Capability::ContainerAdmin, reused));
    assert!(!scoped.allows_resource(0, Capability::ContainerAdmin, wrong_kind));
    assert!(!scoped.allows_resource(1, Capability::ContainerAdmin, resource));
    assert!(!scoped.allows_resource(0, Capability::DiskRead, resource));
    assert!(!scoped.child().allows_resource(0, Capability::ContainerAdmin, resource));
    assert!(boot.delegate_resource(0, ordinary, 0, Capability::ContainerAdmin, invalid).is_none());
    assert!(scoped.delegate(0, ordinary, 0, update).is_none());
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
    assert!(!Credentials { uid: 0, gid: 0, groups: [0; 16], group_count: 0, effective: 0, inheritable: 0, scope: Scope::Global, restrictions: 0 }
        .allows(0, Capability::Shutdown));
};
