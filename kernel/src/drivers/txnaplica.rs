//! Thin kernel entry points for the A2 OTA coordinator.
//!
//! The transaction algorithms and journal validation live in
//! `soso-update-core`; the live-disk coordinator owns the certified ESP
//! decision slot, the namespace lease, trial admission and rollback.
//! Keeping this module as an adapter avoids a second, divergent copy of the
//! updater implementation inside the kernel.

/// Recover or admit the early A2 boot transition before userspace starts.
/// Production kernels keep OTA disabled and therefore perform no write here.
pub fn recuperar() -> bool {
    #[cfg(feature = "v12-native-ota-writer-dev")]
    {
        crate::drivers::live_disk::recuperar_native()
    }
    #[cfg(not(feature = "v12-native-ota-writer-dev"))]
    {
        true
    }
}

/// PID 1 may confirm a disposable A2 trial only after the kernel health
/// checks have completed. All other builds reject this entry point.
pub fn confirmar() -> bool {
    #[cfg(feature = "v12-test-ota-guest-write")]
    {
        match crate::drivers::live_disk::confirm_a2_trial_after_health() {
            Ok(confirmed)=>confirmed,
            Err(e)=>{
                crate::println!("V12_OTA_A2_CONFIRM_REJECTED: {e}");
                false
            }
        }
    }
    #[cfg(not(feature = "v12-test-ota-guest-write"))]
    {
        false
    }
}
