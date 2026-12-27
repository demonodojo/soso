//! Pure FPU format contract shared by kernel and host tests. No privileged
//! instructions here. Keep the 1024-byte signal/process ABI in both modes.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Mode {
    Fx = 1,
    Xsave = 2,
}

pub const XSAVE_MASK: u64 = 7;

pub fn select(xsave: bool, avx: bool) -> Mode {
    if xsave && avx { Mode::Xsave } else { Mode::Fx }
}

pub fn initial(mode: Mode) -> [u8; 1024] {
    let mut bytes = [0; 1024];
    // FXRSTOR actually loads the legacy x87 control word. An all-zero word
    // unmasks x87 exceptions; architecturally initialized FCW is 0x037f.
    bytes[..2].copy_from_slice(&0x037fu16.to_le_bytes());
    bytes[24..28].copy_from_slice(&0x1f80u32.to_le_bytes());
    bytes[28..32].copy_from_slice(&0xffbfu32.to_le_bytes());
    if mode == Mode::Xsave {
        // Preserve the existing XSAVE initial-state convention: SSE present,
        // x87 and AVX initialized by XRSTOR.
        bytes[512..520].copy_from_slice(&2u64.to_le_bytes());
    }
    bytes
}

/// The signal frame is user-controlled. Neither restore backend may
/// receive an invalid MXCSR. For FX there must be no XSAVE extension.
pub fn valid(mode: Mode, area: &[u8; 1024]) -> bool {
    let mxcsr = u32::from_le_bytes(area[24..28].try_into().unwrap());
    if mxcsr & !0xffbf != 0 { return false; }
    match mode {
        Mode::Fx => area[512..].iter().all(|&b| b == 0),
        Mode::Xsave => {
            let word = |off: usize| u64::from_le_bytes(area[off..off+8].try_into().unwrap());
            word(512) & !XSAVE_MASK == 0 && word(520) == 0
                && area[528..576].iter().all(|&b| b == 0)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn select_only_xsave_with_avx() {
        assert_eq!(select(false, false), Mode::Fx);
        assert_eq!(select(false, true), Mode::Fx);
        assert_eq!(select(true, false), Mode::Fx);
        assert_eq!(select(true, true), Mode::Xsave);
    }
    #[test]
    fn initial_images_are_valid_and_mask_exceptions() {
        for mode in [Mode::Fx, Mode::Xsave] {
            let a = initial(mode);
            assert!(valid(mode, &a));
            assert_eq!(u16::from_le_bytes(a[..2].try_into().unwrap()), 0x037f);
            assert_eq!(u32::from_le_bytes(a[24..28].try_into().unwrap()), 0x1f80);
        }
        assert!(initial(Mode::Fx)[512..].iter().all(|&b| b == 0));
        assert_eq!(initial(Mode::Xsave)[512], 2);
    }
    #[test]
    fn rejects_bad_mxcsr_and_incompatible_extension() {
        for mode in [Mode::Fx, Mode::Xsave] {
            let mut a = initial(mode);
            a[27] = 0x80;
            assert!(!valid(mode, &a));
            a = initial(mode);
            a[520] = 1;
            assert!(!valid(mode, &a));
            a = initial(mode);
            a[528] = 1;
            assert!(!valid(mode, &a));
        }
        assert!(!valid(Mode::Fx, &initial(Mode::Xsave)));
        let mut a = initial(Mode::Xsave);
        a[512] |= 8;
        assert!(!valid(Mode::Xsave, &a));
        let mut a = initial(Mode::Fx);
        a[832] = 1;
        assert!(!valid(Mode::Fx, &a));
    }
}
