//! Descriptores en bruto de los sockets de `std::net`.
//!
//! No es `std::os::fd`: ese trae `OwnedFd`/`BorrowedFd` e `impl`s para
//! ficheros, tuberías y E/S estándar que la PAL de soso no expone. Aquí sólo
//! está lo que necesita un selector como el de `mio`: sacar el número de
//! descriptor de un socket para pasárselo a `SYS_ESPERAR`, y volver a
//! envolverlo.

#![unstable(feature = "soso_io", issue = "none")]

use crate::net::{TcpListener, TcpStream, UdpSocket};
use crate::sys::{AsInner, FromInner, IntoInner};

/// Un descriptor de soso.
pub type RawFd = u64;

/// Tipos con un descriptor de soso dentro.
pub trait AsRawFd {
    fn as_raw_fd(&self) -> RawFd;
}

/// Tipos que se pueden construir desde un descriptor.
pub trait FromRawFd {
    /// # Safety
    /// `fd` debe estar abierto, ser del tipo adecuado y no tener otro dueño:
    /// el valor devuelto lo cerrará.
    unsafe fn from_raw_fd(fd: RawFd) -> Self;
}

/// Tipos que se pueden deshacer en su descriptor sin cerrarlo.
pub trait IntoRawFd {
    fn into_raw_fd(self) -> RawFd;
}

macro_rules! descriptores {
    ($($t:ident),*) => {$(
        impl AsRawFd for $t {
            fn as_raw_fd(&self) -> RawFd {
                self.as_inner().fd()
            }
        }

        impl FromRawFd for $t {
            unsafe fn from_raw_fd(fd: RawFd) -> Self {
                $t::from_inner(crate::sys::net::$t::from_fd(fd))
            }
        }

        impl IntoRawFd for $t {
            fn into_raw_fd(self) -> RawFd {
                self.into_inner().into_fd()
            }
        }
    )*};
}

descriptores!(TcpStream, TcpListener, UdpSocket);
