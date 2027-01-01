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
    // Instalador: discos en crudo, la petición de arranque al shim y la pausa
    // de los logs mientras copia. Desde un sistema instalado `raw_disk` sigue
    // sin dejarle leer ni escribir: sólo sirve en un live.
    Entrada {
        nombre: "soso-install",
        sha256: option_env!("SOSO_CAPA_SOSO_INSTALL_SHA256"),
        capacidades: 1 << Capability::DiskRead as u8 | 1 << Capability::DiskWrite as u8
            | 1 << Capability::SystemUpdate as u8 | 1 << Capability::LogWrite as u8,
    },
    // La orden `wifi` es de la propia shell. Lo que ésta lance no lo hereda.
    Entrada {
        nombre: "sosh",
        sha256: option_env!("SOSO_CAPA_SOSH_SHA256"),
        capacidades: 1 << Capability::Wifi as u8,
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

/// Programas que además se admiten **firmados**, para poder arreglarlos por el
/// catálogo sin cambiar de kernel. `soso-update` es el único: un cliente roto
/// atado por digest a su kernel dejaría la máquina sin actualizaciones.
const FIRMADOS: &[(&str, u64)] = &[("soso-update", 1 << Capability::SystemUpdate as u8)];

/// Claves públicas que aceptan firmas, fijadas al compilar (`config/firma/`).
/// Si la lista no se puede leer entera no vale ninguna.
pub(crate) fn claves_de_firma() -> alloc::vec::Vec<alloc::vec::Vec<u8>> {
    soso_firma::parse_keys(option_env!("SOSO_FIRMA_CLAVES").unwrap_or("")).unwrap_or_default()
}

/// La única forma de verificar una firma en el kernel: en su propia pila, que
/// en la de una CPU no cabe (ver `pila`).
pub(crate) fn verificar_firma(data: &[u8]) -> Option<soso_firma::Claim> {
    let claves = claves_de_firma();
    if claves.is_empty() { return None; }
    super::pila::con_pila_propia(|| soso_firma::verify(data, &claves))
}

/// Versión firmada más antigua que se admite. Se sube a mano, y sólo cuando se
/// publica el arreglo de un fallo de seguridad del cliente: subirla con cada
/// kernel volvería a atar el uno al otro.
fn version_minima() -> soso_firma::Version {
    let mut n = option_env!("SOSO_FIRMA_MINIMA").unwrap_or("0.0.0").split('.')
        .map(|p| p.parse::<u32>().unwrap_or(u32::MAX));
    let mut siguiente = || n.next().unwrap_or(u32::MAX);
    (siguiente(), siguiente(), siguiente())
}

fn permitidas_por_firma(data: &[u8]) -> (u64, &'static str) {
    let Some(claim) = verificar_firma(data) else { return (0, "") };
    if claim.version < version_minima() {
        crate::klogln!("capa: firma válida de una versión retirada {:?}", claim.version);
        return (0, "");
    }
    // Lo firmado nunca amplía lo que este kernel está dispuesto a conceder.
    FIRMADOS.iter().find(|(nombre, _)| claim.is_named(nombre))
        .map_or((0, ""), |(nombre, tope)| (claim.capabilities & tope, *nombre))
}

/// Lo que sólo puede pedir root, aunque el programa esté admitido: cambia la
/// máquina para todos sus usuarios.
const SOLO_ROOT: u64 = 1 << Capability::SystemUpdate as u8
    | 1 << Capability::Shutdown as u8
    | 1 << Capability::ModelStore as u8
    | 1 << Capability::DiskRead as u8
    | 1 << Capability::DiskWrite as u8
    | 1 << Capability::Wifi as u8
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
    let (permitidas, nombre) = match permitidas(&digest) {
        (0, _) => permitidas_por_firma(data),
        exacta => exacta,
    };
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
        for (nombre, tope) in super::FIRMADOS {
            assert_eq!(tope & super::SECURITY_ADMIN, 0, "{nombre}");
        }
    }
}
