//! `IsTerminal` en soso: pregunta al kernel con `SYS_ISATTY`.
//!
//! soso no tiene `std::os::fd`, así que no hay un `AsFd` del que sacar el
//! descriptor como en `isatty.rs`. La macro `impl_is_terminal!` de
//! `io/stdio.rs` llama a esta función con siete tipos concretos —`File`,
//! `Stdin`, `Stdout`, `Stderr` y sus `*Lock`—; la especialización da a cada uno
//! su descriptor y deja «no es terminal» para cualquier otro.
//!
//! Antes caía en `unsupported`, que contesta siempre `false`: los programas
//! portados no veían nunca un terminal (sin color automático) y ripgrep creía
//! que podía leer de stdin.

use crate::fs::File;
use crate::io::{Stderr, StderrLock, Stdin, StdinLock, Stdout, StdoutLock};
use crate::sys::AsInner;

trait Descriptor {
    fn descriptor(&self) -> Option<u64>;
}

impl<T> Descriptor for T {
    default fn descriptor(&self) -> Option<u64> {
        None
    }
}

macro_rules! fijo {
    ($fd:expr => $($t:ty),*) => {$(
        impl Descriptor for $t {
            fn descriptor(&self) -> Option<u64> {
                Some($fd)
            }
        }
    )*};
}

fijo!(0 => Stdin, StdinLock<'_>);
fijo!(1 => Stdout, StdoutLock<'_>);
fijo!(2 => Stderr, StderrLock<'_>);

impl Descriptor for File {
    fn descriptor(&self) -> Option<u64> {
        Some(self.as_inner().as_raw_fd())
    }
}

pub fn is_terminal<T>(t: &T) -> bool {
    match t.descriptor() {
        Some(fd) => unsafe { soso_rt::syscall1(soso_rt::SYS_ISATTY, fd) > 0 },
        None => false,
    }
}
