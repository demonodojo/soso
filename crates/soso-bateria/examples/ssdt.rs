//! Escribe la SSDT de batería sintética para QEMU:
//!
//!     cargo run -p soso-bateria --example ssdt -- target/bateria.aml
//!     SOSO_QEMU_ACPITABLE=target/bateria.aml cargo xtask run

fn main() {
    let ruta = std::env::args().nth(1).unwrap_or_else(|| "target/bateria.aml".into());
    std::fs::write(&ruta, soso_bateria::sintetico::ssdt()).unwrap();
    println!("{ruta}");
}
