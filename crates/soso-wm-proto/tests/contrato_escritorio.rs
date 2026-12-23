//! Contrato entre soso y el escritorio (`escritorio/`), que algún día vivirá
//! en otro repositorio (ver `escritorio/CONTRATO.md`).
//!
//! El escritorio está en Sal y no puede importar estas constantes: las repite.
//! Esta prueba lee sus fuentes y comprueba que cada número coincide con su
//! pareja de este lado:
//! - el protocolo cliente ↔ WM con este crate y con `libsoso::ventana`;
//! - los comandos de GPU que ejecuta el kernel (`GSCEN`, `GPRIM`…) con este
//!   crate;
//! - las syscalls con `soso-abi`.
//!
//! Si falla, uno de los dos lados cambió sin el otro. En QEMU eso se ve como un
//! escritorio que no pinta o un cliente que no recibe nada, no como un error.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use soso_wm_proto as proto;

fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// Raíz de las fuentes Sal del escritorio. Con el escritorio en otro
/// repositorio, `SOSO_ESCRITORIO` apunta a su checkout.
fn escritorio() -> PathBuf {
    match std::env::var_os("SOSO_ESCRITORIO") {
        Some(p) => PathBuf::from(p),
        None => repo().join("escritorio"),
    }
}

/// Funciones Sal constantes: `fn nombre() -> Int` cuyo cuerpo es un literal
/// entero (se saltan comentarios y líneas vacías).
fn constantes_sal(fichero: &str) -> BTreeMap<String, i64> {
    let ruta = escritorio().join("src").join(fichero);
    let texto = std::fs::read_to_string(&ruta)
        .unwrap_or_else(|e| panic!("no pude leer {}: {e}", ruta.display()));
    let mut out = BTreeMap::new();
    let mut lineas = texto.lines();
    while let Some(l) = lineas.next() {
        let Some(resto) = l.strip_prefix("fn ") else { continue };
        let Some(nombre) = resto.strip_suffix("() -> Int") else { continue };
        let cuerpo = lineas
            .by_ref()
            .map(str::trim)
            .find(|c| !c.is_empty() && !c.starts_with('#'));
        if let Some(Ok(v)) = cuerpo.map(str::parse::<i64>) {
            out.insert(nombre.to_string(), v);
        }
    }
    out
}

fn comprobar(fichero: &str, pares: &[(&str, i64)]) {
    let sal = constantes_sal(fichero);
    let mut errores = Vec::new();
    for (nombre, rust) in pares {
        match sal.get(*nombre) {
            None => errores.push(format!("{fichero}: falta `fn {nombre}() -> Int` con un literal")),
            Some(v) if v != rust => {
                errores.push(format!("{fichero}: {nombre} = {v} en Sal, {rust} en Rust"))
            }
            Some(_) => {}
        }
    }
    assert!(errores.is_empty(), "contrato roto:\n{}", errores.join("\n"));
}

#[test]
fn protocolo_cliente_wm() {
    use proto::op;
    comprobar(
        "proto.sal",
        &[
            ("msg_len", proto::MSG_LEN as i64),
            ("proto_version", proto::VERSION as i64),
            ("op_hola", op::HOLA as i64),
            ("op_crear", op::CREAR as i64),
            ("op_danio", op::DANIO as i64),
            ("op_titulo", op::TITULO as i64),
            ("op_cerrar_cli", op::CERRAR_CLI as i64),
            ("op_ventana", op::VENTANA as i64),
            ("op_tecla", op::TECLA as i64),
            ("op_raton", op::RATON as i64),
            ("op_foco", op::FOCO as i64),
            ("op_redim", op::REDIM as i64),
            ("op_cerrar_wm", op::CERRAR_WM as i64),
            ("op_fotograma", op::FOTOGRAMA as i64),
            ("op_tema", op::TEMA as i64),
            ("op_escala", op::ESCALA as i64),
            ("op_visible", op::VISIBLE as i64),
        ],
    );
}

/// `libsoso::ventana` (el cliente de `soso-web`) repite las constantes para no
/// añadir dependencias a libsoso, que también se compila dentro de soso. El
/// `HOLA` y el `CREAR` van con literales (`put_u32(&mut hola, 0, 1)`): tocar
/// ese fichero cambia los números de línea que llevan dentro todos los
/// binarios y obligaría a sacar versiones nuevas de paquetes que no cambian.
#[test]
fn cliente_libsoso() {
    use proto::op;
    let ruta = repo().join("user/libsoso/src/ventana.rs");
    let texto = std::fs::read_to_string(&ruta).unwrap();
    let mut consts = BTreeMap::new();
    for l in texto.lines() {
        let Some(resto) = l.strip_prefix("const ") else { continue };
        let Some((nombre, valor)) = resto.split_once(':') else { continue };
        let Some((_, v)) = valor.split_once('=') else { continue };
        if let Ok(v) = v.trim().trim_end_matches(';').parse::<i64>() {
            consts.insert(nombre.trim().to_string(), v);
        }
    }
    // Literales de `put_u32(&mut <msg>, <off>, <valor>)`.
    for (msg, off, rust, que) in [
        ("hola", 0, op::HOLA as i64, "op HOLA"),
        ("hola", 4, proto::VERSION as i64, "versión del protocolo"),
        ("crear", 0, op::CREAR as i64, "op CREAR"),
    ] {
        let patron = format!("put_u32(&mut {msg}, {off}, ");
        let valor = texto
            .lines()
            .find_map(|l| l.trim().strip_prefix(patron.as_str()))
            .and_then(|r| r.strip_suffix(");"))
            .and_then(|v| v.trim().parse::<i64>().ok());
        assert_eq!(valor, Some(rust), "ventana.rs: {que} (`{patron}…`)");
    }
    let pares: &[(&str, i64)] = &[
        ("WM_PORT", proto::WM_PORT as i64),
        ("MSG_LEN", proto::MSG_LEN as i64),
        ("OP_DANIO", op::DANIO as i64),
        ("OP_TITULO", op::TITULO as i64),
        ("OP_CERRAR_CLI", op::CERRAR_CLI as i64),
        ("OP_VENTANA", op::VENTANA as i64),
        ("OP_TECLA", op::TECLA as i64),
        ("OP_RATON", op::RATON as i64),
        ("OP_FOCO", op::FOCO as i64),
        ("OP_REDIM", op::REDIM as i64),
        ("OP_CERRAR_WM", op::CERRAR_WM as i64),
        ("OP_TEMA", op::TEMA as i64),
        ("OP_ESCALA", op::ESCALA as i64),
        ("OP_VISIBLE", op::VISIBLE as i64),
    ];
    let mut errores = Vec::new();
    for (nombre, rust) in pares {
        match consts.get(*nombre) {
            None => errores.push(format!("ventana.rs: falta `const {nombre}`")),
            Some(v) if v != rust => errores.push(format!("ventana.rs: {nombre} = {v}, proto {rust}")),
            Some(_) => {}
        }
    }
    assert!(errores.is_empty(), "contrato roto:\n{}", errores.join("\n"));
}

#[test]
fn protocolo_wm_compositor() {
    use proto::comp;
    comprobar(
        "comp_proto.sal",
        &[
            ("op_comp_escena", comp::ESCENA as i64),
            ("op_comp_frame", comp::FRAME as i64),
            ("op_comp_bind", comp::BIND as i64),
            ("op_comp_geom", comp::GEOM as i64),
            ("op_comp_dmap", comp::DMAP as i64),
            ("op_comp_commit", comp::COMMIT as i64),
            ("op_comp_prims", comp::PRIMS as i64),
            ("op_comp_prims_ack", comp::PRIMS_ACK as i64),
            ("comp_prims_max_len", comp::PRIMS_MAX_LEN as i64),
            ("comp_geom_hidden", comp::GEOM_HIDDEN as i64),
            ("comp_geom_opaque", comp::GEOM_OPAQUE as i64),
            ("comp_commit_clear_rt", comp::COMMIT_CLEAR_RT as i64),
        ],
    );
}

/// Comandos que el compositor manda al kernel con `gpu_submit`.
#[test]
fn comandos_gpu_del_kernel() {
    use proto::{gfram, gpres, gprim, gscen, guprc, nvdisp};
    comprobar(
        "comp_gscen_layout.sal",
        &[
            ("comp_guprc_len", guprc::LEN as i64),
            ("comp_gscen_hdr_len", gscen::HEADER_LEN as i64),
            ("comp_gscen_quad_len", gscen::QUAD_BYTES as i64),
            ("comp_gscen_max_quads", gscen::MAX_QUADS as i64),
            ("comp_gscen_flag_clear", gscen::FLAG_CLEAR_RT as i64),
        ],
    );
    comprobar(
        "comp_gprim_layout.sal",
        &[
            ("comp_gprim_hdr_len", gprim::HEADER_LEN as i64),
            ("comp_gprim_max", gprim::MAX_PRIMS as i64),
            ("comp_gprim_flag_no_present", gprim::FLAG_NO_PRESENT as i64),
        ],
    );
    comprobar("comp_gfram_layout.sal", &[("comp_gfram_len", gfram::LEN as i64)]);
    comprobar("comp_gpres_layout.sal", &[("comp_gpres_len", gpres::LEN as i64)]);
    comprobar(
        "comp_nvdisp_layout.sal",
        &[
            ("nvdisp_head_w", nvdisp::HEAD_WIDTH as i64),
            ("nvdisp_head_h", nvdisp::HEAD_HEIGHT as i64),
            ("nvdisp_head_pitch", nvdisp::HEAD_PITCH as i64),
            ("nvdisp_head_fb_vram", nvdisp::HEAD_FB_VRAM as i64),
        ],
    );
    use gprim::{kind, off};
    comprobar(
        "escena.sal",
        &[
            ("esc_prim_bytes", gprim::PRIM_BYTES as i64),
            ("esc_k_nada", kind::NADA as i64),
            ("esc_k_solido", kind::SOLIDO as i64),
            ("esc_k_degradado", kind::DEGRADADO as i64),
            ("esc_k_rrect", kind::RRECT as i64),
            ("esc_k_anillo", kind::ANILLO as i64),
            ("esc_k_rejilla", kind::REJILLA as i64),
            ("esc_k_sombra", kind::SOMBRA as i64),
            ("esc_o_kind", off::KIND as i64),
            ("esc_o_x0", off::X0 as i64),
            ("esc_o_y0", off::Y0 as i64),
            ("esc_o_x1", off::X1 as i64),
            ("esc_o_y1", off::Y1 as i64),
            ("esc_o_c0", off::C0 as i64),
            ("esc_o_c1", off::C1 as i64),
            ("esc_o_alfa", off::ALFA as i64),
            ("esc_o_radios", off::RADIOS as i64),
            ("esc_o_borde_c", off::BORDE_C as i64),
            ("esc_o_borde_w", off::BORDE_W as i64),
            ("esc_o_ix0", off::IX0 as i64),
            ("esc_o_iy0", off::IY0 as i64),
            ("esc_o_ix1", off::IX1 as i64),
            ("esc_o_iy1", off::IY1 as i64),
            ("esc_o_flags", off::FLAGS as i64),
        ],
    );
}

/// Cada `fn sys_*() -> Int` de `soso.sal` tiene que estar aquí y valer lo
/// mismo que en `soso-abi`: una syscall nueva en el escritorio obliga a
/// añadirla a la lista.
#[test]
fn syscalls() {
    use soso_abi as abi;
    let pares: &[(&str, u64)] = &[
        ("sys_read", abi::SYS_READ),
        ("sys_write", abi::SYS_WRITE),
        ("sys_open", abi::SYS_OPEN),
        ("sys_close", abi::SYS_CLOSE),
        ("sys_getdents", abi::SYS_GETDENTS),
        ("sys_sleep_ms", abi::SYS_SLEEP_MS),
        ("sys_uptime_ms", abi::SYS_UPTIME_MS),
        ("sys_read_timeout", abi::SYS_READ_TIMEOUT),
        ("sys_write_timeout", abi::SYS_WRITE_TIMEOUT),
        ("sys_tcp_listen", abi::SYS_TCP_LISTEN),
        ("sys_tcp_accept", abi::SYS_TCP_ACCEPT),
        ("sys_tcp_connect", abi::SYS_TCP_CONNECT),
        ("sys_kill", abi::SYS_KILL),
        ("sys_spawn_io", abi::SYS_SPAWN_IO),
        ("sys_cap_request", abi::SYS_CAP_REQUEST),
        ("cap_gpu", abi::CAP_GPU),
        ("cap_display_input", abi::CAP_DISPLAY_INPUT),
        ("sys_fb_info", abi::SYS_FB_INFO),
        ("sys_fb_set_mode", abi::SYS_FB_SET_MODE),
        ("sys_fb_present_rect", abi::SYS_FB_PRESENT_RECT),
        ("sys_fb_keepalive", abi::SYS_FB_KEEPALIVE),
        ("sys_sigaction", abi::SYS_SIGACTION),
        ("sys_input_poll", abi::SYS_INPUT_POLL),
        ("sys_esperar", abi::SYS_ESPERAR),
        ("sys_pty_open", abi::SYS_PTY_OPEN),
        ("sys_pty_resize", abi::SYS_PTY_RESIZE),
        ("sys_shm_create", abi::SYS_SHM_CREATE),
        ("sys_shm_map", abi::SYS_SHM_MAP),
        ("sys_shm_free", abi::SYS_SHM_FREE),
        ("sys_shm_grant", abi::SYS_SHM_GRANT),
        ("sys_tcp_peer_pid", abi::SYS_TCP_PEER_PID),
        ("sys_gpu_info", abi::SYS_GPU_INFO),
        ("sys_gpu_alloc", abi::SYS_GPU_ALLOC),
        ("sys_gpu_map", abi::SYS_GPU_MAP),
        ("sys_gpu_submit", abi::SYS_GPU_SUBMIT),
        ("sys_gpu_free", abi::SYS_GPU_FREE),
    ];
    let lista: Vec<(&str, i64)> = pares.iter().map(|(n, v)| (*n, *v as i64)).collect();
    comprobar("soso.sal", &lista);
    let sin_pareja: Vec<String> = constantes_sal("soso.sal")
        .into_keys()
        .filter(|n| n.starts_with("sys_") && !pares.iter().any(|(p, _)| p == n))
        .collect();
    assert!(
        sin_pareja.is_empty(),
        "syscalls de soso.sal sin comprobar contra soso-abi (añádelas a la lista): {sin_pareja:?}"
    );
}
