//! The boot keyring on the emulator. PCRs restart from zero with it, as on a
//! reboot: the same measurement opens the keyring again, another does not.
extern crate std;
use super::*;
use crate::boot_keyring::{Keyring,RecoveryKey,tests::{secrets,same,forced_unseal},tpm::{Pcrs,measure}};

/// PCR of the kernel in this test; the firmware ones are not touched.
const KERNEL:u32=11;
const MASK:u32=(1<<4)|(1<<KERNEL);
const DEVICE:[u8;16]=[21;16];
const BINDING:[u8;32]=[22;32];

#[test]
#[ignore="requires isolated swtpm restart fixture; use scripts/test-swtpm-pool.sh"]
fn swtpm_boot_keyring_follows_the_measured_kernel(){
    let dir=PathBuf::from(env::var_os("SOSO_SWTPM_FIXTURE_DIR").unwrap());
    let mut tpm=Socket{path:dir.join("tpm.sock"),fenced:false};
    let original=secrets();
    let (first,second,foreign)=(digest(b"kernel one"),digest(b"kernel two"),digest(b"not ours"));
    let save=|name:&str,ring:&Keyring|fs::write(dir.join(name),ring.encode()).unwrap();
    let load=|name:&str|Keyring::decode(&fs::read(dir.join(name)).unwrap(),DEVICE,BINDING).unwrap();
    match env::var("SOSO_SWTPM_FIXTURE_PHASE").unwrap().as_str(){
        "write"=>{
            let (mut ring,unlocked,recovery)=Keyring::create(DEVICE,BINDING,1,&original).unwrap();
            assert!(ring.unlock_with_tpm(&mut tpm).is_err());
            assert!(Pcrs::read(&mut tpm,0).is_err());
            // Sealed from a prediction, before that kernel is measured.
            let clean=Pcrs::read(&mut tpm,MASK).unwrap();
            let expected=clean.extended(KERNEL,first).unwrap();
            unlocked.enroll_tpm(&mut ring,0,&mut tpm,&expected).unwrap();
            assert!(ring.unlock_with_tpm(&mut tpm).is_err());
            measure(&mut tpm,KERNEL,first).unwrap();
            assert_eq!(Pcrs::read(&mut tpm,MASK).unwrap(),expected);
            // More rounds than the TPM has room for: nothing stays loaded.
            for _ in 0..8{assert!(same(&ring.unlock_with_tpm(&mut tpm).unwrap().1,&original));}
            // An update seals the next kernel while the current one runs.
            let (unlocked,_)=ring.unlock_with_tpm(&mut tpm).unwrap();
            let next=Pcrs::read(&mut tpm,MASK).unwrap().after_restart(KERNEL,second).unwrap();
            assert_eq!(next,clean.extended(KERNEL,second).unwrap());
            unlocked.enroll_tpm(&mut ring,1,&mut tpm,&next).unwrap();
            save("boot-keyring",&ring);
            fs::write(dir.join("boot-recovery"),recovery.to_text().as_bytes()).unwrap();
            // Closing the slots after taking the secrets out.
            measure(&mut tpm,KERNEL,digest(b"closed")).unwrap();
            for _ in 0..8{assert!(ring.unlock_with_tpm(&mut tpm).is_err());}
        },
        "recover"=>{
            let mut ring=load("boot-keyring");
            // Nothing measured yet, then the kernel of the update.
            assert!(ring.unlock_with_tpm(&mut tpm).is_err());
            measure(&mut tpm,KERNEL,second).unwrap();
            let (unlocked,opened)=ring.unlock_with_tpm(&mut tpm).unwrap();
            assert!(same(&opened,&original));
            // The PCR check of the keyring is not the lock: the TPM is.
            forced_unseal(&ring,1,&mut tpm).unwrap();
            for _ in 0..8{assert!(forced_unseal(&ring,0,&mut tpm).is_err());}
            ring.clear_tpm_slot(1).unwrap();
            assert!(ring.tpm_slot_used(0).unwrap());
            assert!(ring.unlock_with_tpm(&mut tpm).is_err());
            // A kernel that nobody sealed needs the recovery key, which can
            // then seal what is running.
            measure(&mut tpm,KERNEL,foreign).unwrap();
            assert!(load("boot-keyring").unlock_with_tpm(&mut tpm).is_err());
            let text=fs::read_to_string(dir.join("boot-recovery")).unwrap();
            let (recovered,opened)=ring.unlock_with_recovery(&RecoveryKey::parse(&text).unwrap()).unwrap();
            assert!(same(&opened,&original));
            let now=Pcrs::read(&mut tpm,MASK).unwrap();
            recovered.enroll_tpm(&mut ring,1,&mut tpm,&now).unwrap();
            assert!(same(&ring.unlock_with_tpm(&mut tpm).unwrap().1,&original));
            let next=unlocked.replace_recovery(&mut ring).unwrap();
            assert!(ring.unlock_with_recovery(&RecoveryKey::parse(&text).unwrap()).is_err());
            assert!(same(&ring.unlock_with_recovery(&next).unwrap().1,&original));
        },
        _=>panic!("invalid fixture phase"),
    }
}
