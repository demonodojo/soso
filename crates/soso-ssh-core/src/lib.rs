//! Cliente SSH de soso, sin E/S.
//!
//! - [`orden`]: la línea de órdenes de `ssh`.
//! - [`claves`]: la identidad propia y las claves públicas en texto.
//! - [`conocidos`]: qué clave tenía cada servidor la última vez.
//! - [`sesion`]: la conversación con el servidor.

#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod base64;
pub mod claves;
pub mod conocidos;
pub mod orden;
pub mod sesion;
