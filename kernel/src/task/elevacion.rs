//! «sudo de capacidades»: elevación explícita, acotada y auditada.
//!
//! Sobre una raíz v12 las sesiones SSH son uid 0 **sin capacidades**. Un
//! proceso puede pedir capacidades para su **siguiente** spawn
//! (`SYS_CAP_REQUEST`); el kernel sólo las concede si el ELF exacto que va a
//! ejecutarse figura en una política **compilada en el kernel**. La sesión
//! puede escribir `/etc`, `/bin` y `/lib` (uid 0 es dueño de todo lo de root),
//! así que ninguna política que viva en la raíz serviría: el ancla tiene que
//! estar donde la sesión no llega.
//!
//! La concesión pasa por `Credentials::delegate`: sustituye en vez de
//! acumular, no es heredable y nunca incluye `SecurityAdmin`. Cada concesión y
//! cada denegación queda en la auditoría de seguridad y en el log del kernel.
//! Diseño: docs/PLAN-CAPACIDADES-SSH.md.

use alloc::collections::BTreeMap;
use spin::Mutex;

use super::credentials::Capability;

/// Peticiones pendientes, por pid. Se consumen en el siguiente spawn del
/// proceso. Los pids no se reutilizan dentro de un arranque; el tope evita
/// que un proceso que pide y nunca lanza haga crecer la tabla sin límite.
static PENDIENTES: Mutex<BTreeMap<u64, u64>> = Mutex::new(BTreeMap::new());
const MAX_PENDIENTES: usize = 64;

/// Una entrada de la política: el SHA-256 del ELF exacto y lo que puede pedir.
struct Entrada {
    nombre: &'static str,
    sha256: Option<&'static str>,
    capacidades: u64,
}

/// La política. Los digests los fija xtask al compilar el kernel a partir de
/// los binarios que van en la imagen; si falta uno, esa entrada no autoriza
/// nada (falla cerrada).
const POLITICA: &[Entrada] = &[
    Entrada {
        nombre: "soso-update",
        sha256: option_env!("SOSO_CAPA_SOSO_UPDATE_SHA256"),
        capacidades: 1 << Capability::SystemUpdate as u8,
    },
    // Servidor de `ask` y órdenes de modelos. La telemetría es la memoria libre:
    // sin ella el planificador cree que no cabe nada en RAM.
    Entrada {
        nombre: "soso-llm",
        sha256: option_env!("SOSO_CAPA_SOSO_LLM_SHA256"),
        capacidades: 1 << Capability::Gpu as u8 | 1 << Capability::Telemetry as u8,
    },
    // Compositor del escritorio: compone en la GPU y presenta en la pantalla.
    Entrada {
        nombre: "soso-comp",
        sha256: option_env!("SOSO_CAPA_SOSO_COMP_SHA256"),
        capacidades: 1 << Capability::Gpu as u8 | 1 << Capability::DisplayInput as u8,
    },
    // Dictado: micrófono, y la GPU para transcribir.
    Entrada {
        nombre: "soso-voz",
        sha256: option_env!("SOSO_CAPA_SOSO_VOZ_SHA256"),
        capacidades: 1 << Capability::Audio as u8 | 1 << Capability::Gpu as u8,
    },
    // Importar y borrar modelos.
    Entrada {
        nombre: "soso-hf",
        sha256: option_env!("SOSO_CAPA_SOSO_HF_SHA256"),
        capacidades: 1 << Capability::ModelStore as u8,
    },
    // Contenedores. Sin las funciones de contenedores de v12 en el kernel no se
    // concede: `socker` sigue listando y borrando, pero no lanza nada.
    Entrada {
        nombre: "socker",
        sha256: if cfg!(any(feature = "v12-containers", feature = "v12-test-overlay")) {
            option_env!("SOSO_CAPA_SOCKER_SHA256")
        } else { None },
        capacidades: 1 << Capability::ContainerAdmin as u8,
    },
    Entrada {
        nombre: "halt",
        sha256: option_env!("SOSO_CAPA_HALT_SHA256"),
        capacidades: 1 << Capability::Shutdown as u8,
    },
    Entrada {
        nombre: "reboot",
        sha256: option_env!("SOSO_CAPA_REBOOT_SHA256"),
        capacidades: 1 << Capability::Shutdown as u8,
    },
];

/// Lo que sólo puede pedir root, aunque el programa esté admitido: cambia la
/// máquina para todos sus usuarios.
const SOLO_ROOT: u64 = 1 << Capability::SystemUpdate as u8
    | 1 << Capability::Shutdown as u8
    | 1 << Capability::ModelStore as u8
    | 1 << Capability::ContainerAdmin as u8;

const SECURITY_ADMIN: u64 = 1 << Capability::SecurityAdmin as u8;

/// Valida y registra la petición del proceso `pid`. Sustituye a una anterior
/// sin consumir.
pub(super) fn pedir(pid: u64, contenedor: u64, mascara: u64) -> Result<u64, i64> {
    use soso_abi as abi;
    if contenedor != 0 { return Err(-abi::EPERM); }
    if mascara == 0 || !super::Credentials::valid_mask(mascara) || mascara & SECURITY_ADMIN != 0 {
        return Err(-abi::EINVAL);
    }
    let mut pendientes = PENDIENTES.lock();
    if !pendientes.contains_key(&pid) && pendientes.len() >= MAX_PENDIENTES {
        return Err(-abi::EAGAIN);
    }
    pendientes.insert(pid, mascara);
    Ok(0)
}

/// Retira la petición pendiente de `pid`, si la hay. Se llama al empezar el
/// spawn: si falla por lo que sea, la petición no pasa a la orden siguiente.
pub(super) fn consumir(pid: u64) -> u64 {
    PENDIENTES.lock().remove(&pid).unwrap_or(0)
}

/// Lo que la política permite al ELF con este digest (0 si nada).
fn permitidas(digest: &str) -> (u64, &'static str) {
    for e in POLITICA {
        if e.sha256.is_some_and(|d| !d.is_empty() && d.eq_ignore_ascii_case(digest)) {
            return (e.capacidades, e.nombre);
        }
    }
    (0, "")
}

/// Decide la concesión para el ELF `data`, pedida por el usuario `uid`.
/// `Ok(nombre)` si toda la máscara está permitida para ese binario exacto.
pub(super) fn decidir(data: &[u8], mascara: u64, uid: u32) -> Result<&'static str, i64> {
    use soso_abi as abi;
    if mascara == 0 || mascara & SECURITY_ADMIN != 0 { return Err(-abi::EINVAL); }
    if uid != 0 && mascara & SOLO_ROOT != 0 { return Err(-abi::EPERM); }
    // Mismo criterio que la admisión de soso-wm: sin intérprete ni ELF Linux,
    // porque el digest sólo cubre este fichero, no lo que cargaría después.
    if super::elf::linux::marked(data) || super::elf::has_interp(data) {
        return Err(-abi::EACCES);
    }
    let digest = soso_update_core::hex_sha256(data);
    let (permitidas, nombre) = permitidas(&digest);
    if permitidas == 0 || mascara & !permitidas != 0 {
        crate::klogln!("capa: denegada máscara {:#x} a sha256={}", mascara, digest);
        return Err(-abi::EACCES);
    }
    Ok(nombre)
}

#[cfg(test)]
mod tests {
    #[test]
    fn la_politica_nunca_concede_security_admin() {
        for e in super::POLITICA {
            assert_eq!(e.capacidades & super::SECURITY_ADMIN, 0, "{}", e.nombre);
        }
    }
}
