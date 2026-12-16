//! U0: registros durables — envoltura, ranuras por turnos y registros rotos.

use soso_update_core::record::{self, RecordError, SLOTS, SLOT_SIZE};
use soso_update_core::txn::bootrec::{BootRecError, BootRecord, Decision, BOOTREC_SIZE};
use soso_update_core::txn::journal::{Accion, Contenido, Entrada, Journal, JournalError, Progreso};
use soso_update_core::txn::{TxnId, TxnState};

const MAGIC: &str = "SOSOTXN arranque";

fn id() -> TxnId {
    TxnId::from_manifest(b"manifest de prueba")
}

fn contenido(n: u64, c: u8) -> Option<Contenido> {
    Some(Contenido { size: n, hash: (c as char).to_string().repeat(64) })
}

fn diario(estado: TxnState) -> Journal {
    let mut j = Journal::nuevo(id(), "0.3.0", "0.2.9");
    j.estado = estado;
    j.seq = 4;
    j.kernel_nuevo = contenido(1_000_000, b'a');
    j.kernel_anterior = contenido(900_000, b'b');
    j.entradas = vec![
        Entrada {
            accion: Accion::Reemplazar,
            progreso: Progreso::Respaldado,
            path: "bin/sosh".into(),
            nuevo: contenido(200, b'c'),
            respaldo: contenido(180, b'd'),
        },
        Entrada {
            accion: Accion::Crear,
            progreso: Progreso::Respaldado,
            path: "bin/soso-update".into(),
            nuevo: contenido(300, b'e'),
            respaldo: None,
        },
        Entrada {
            accion: Accion::Borrar,
            progreso: Progreso::Respaldado,
            path: "lib/viejo.so".into(),
            nuevo: None,
            respaldo: contenido(50, b'f'),
        },
    ];
    j
}

// ── Envoltura ────────────────────────────────────────────────────────────

#[test]
fn ranura_roundtrip() {
    let raw = record::frame_slot(MAGIC, 1, 7, "clave=valor\n", SLOT_SIZE).unwrap();
    assert_eq!(raw.len(), SLOT_SIZE);
    let f = record::parse(MAGIC, 1, &raw).unwrap();
    assert_eq!(f.seq, 7);
    assert_eq!(f.campo("clave"), Some("valor"));
}

#[test]
fn ranura_vacia_no_es_un_registro_roto() {
    assert_eq!(record::parse(MAGIC, 1, &[0u8; SLOT_SIZE]), Err(RecordError::Vacia));
    assert_eq!(record::parse(MAGIC, 1, &[b'\n'; SLOT_SIZE]), Err(RecordError::Vacia));
    // Flash sin borrar: 0xff también es «nunca escrito».
    assert_eq!(record::parse(MAGIC, 1, &[0xffu8; SLOT_SIZE]), Err(RecordError::Vacia));
}

#[test]
fn escritura_cortada_antes_de_la_suma() {
    let raw = record::frame_slot(MAGIC, 1, 3, "clave=valor\n", SLOT_SIZE).unwrap();
    let cortado = &raw[..20];
    assert_eq!(record::parse(MAGIC, 1, cortado), Err(RecordError::SinSuma));
}

#[test]
fn bit_cambiado_invalida_el_registro() {
    let mut raw = record::frame_slot(MAGIC, 1, 3, "clave=valor\n", SLOT_SIZE).unwrap();
    raw[30] ^= 0x20;
    assert_eq!(record::parse(MAGIC, 1, &raw), Err(RecordError::SumaIncorrecta));
}

#[test]
fn suma_de_otro_registro_no_cuela() {
    let a = record::frame_slot(MAGIC, 1, 3, "clave=a\n", SLOT_SIZE).unwrap();
    let b = record::frame_slot(MAGIC, 1, 3, "clave=b\n", SLOT_SIZE).unwrap();
    // Cuerpo de A con la suma de B: un sector mezclado de dos escrituras.
    let pos = a.windows(4).position(|w| w == b"sum=").unwrap();
    let mut mezcla = a.clone();
    mezcla[pos..pos + 4 + record::SUM_LEN].copy_from_slice(&b[pos..pos + 4 + record::SUM_LEN]);
    assert_eq!(record::parse(MAGIC, 1, &mezcla), Err(RecordError::SumaIncorrecta));
}

#[test]
fn magic_y_formato_desconocidos_se_rechazan() {
    let otro = record::frame_slot("SOSOOTRO", 1, 1, "", SLOT_SIZE).unwrap();
    assert_eq!(record::parse(MAGIC, 1, &otro), Err(RecordError::BadMagic));
    // Formato del futuro: este recuperador no lo entiende y no lo adivina.
    let futuro = record::frame_slot(MAGIC, 9, 1, "", SLOT_SIZE).unwrap();
    assert_eq!(
        record::parse(MAGIC, 1, &futuro),
        Err(RecordError::FormatoDesconocido(9))
    );
}

#[test]
fn registro_mas_grande_que_la_ranura_no_se_trunca() {
    let cuerpo = "x=012345678901234567890123456789\n".repeat(200);
    assert_eq!(
        record::frame_slot(MAGIC, 1, 1, &cuerpo, SLOT_SIZE),
        Err(RecordError::Desbordado)
    );
}

#[test]
fn ranuras_por_turnos_conservan_la_anterior() {
    // Escritura cortada en la ranura que tocaba: la anterior sigue íntegra.
    let mut fichero = vec![0u8; BOOTREC_SIZE];
    let viejo = BootRecord::nuevo(Decision::Armado, id(), "0.3.0", "0.2.9", 8);
    let nuevo = BootRecord::nuevo(Decision::Probando, id(), "0.3.0", "0.2.9", 9);
    assert_ne!(viejo.ranura(), nuevo.ranura());
    let off = viejo.ranura() * SLOT_SIZE;
    fichero[off..off + SLOT_SIZE].copy_from_slice(&viejo.format().unwrap());
    let off = nuevo.ranura() * SLOT_SIZE;
    let bytes = nuevo.format().unwrap();
    fichero[off..off + 40].copy_from_slice(&bytes[..40]); // corte a mitad

    let leido = BootRecord::pick(&fichero).unwrap();
    assert_eq!(leido.decision, Decision::Armado);
    assert_eq!(leido.seq, 8);
}

#[test]
fn se_elige_la_secuencia_mayor_aunque_esté_antes() {
    let mut fichero = vec![0u8; BOOTREC_SIZE];
    for (seq, dec) in [(1u64, Decision::Armado), (2, Decision::Probando), (3, Decision::Confirmado)] {
        let r = BootRecord::nuevo(dec, id(), "0.3.0", "0.2.9", seq);
        let off = r.ranura() * SLOT_SIZE;
        fichero[off..off + SLOT_SIZE].copy_from_slice(&r.format().unwrap());
    }
    assert_eq!(BootRecord::pick(&fichero).unwrap().decision, Decision::Confirmado);
}

#[test]
fn todas_las_ranuras_rotas_no_se_confunde_con_ausente() {
    let mut fichero = vec![0u8; BOOTREC_SIZE];
    for i in 0..SLOTS {
        let r = BootRecord::nuevo(Decision::Armado, id(), "0.3.0", "0.2.9", i as u64);
        let mut bytes = r.format().unwrap();
        bytes[50] ^= 0x01;
        fichero[i * SLOT_SIZE..(i + 1) * SLOT_SIZE].copy_from_slice(&bytes);
    }
    assert_eq!(
        BootRecord::pick(&fichero),
        Err(BootRecError::Registro(RecordError::SumaIncorrecta))
    );
    assert_eq!(
        BootRecord::pick(&vec![0u8; BOOTREC_SIZE]),
        Err(BootRecError::Registro(RecordError::Vacia))
    );
}

// ── Registro de arranque ─────────────────────────────────────────────────

#[test]
fn bootrec_roundtrip() {
    let r = BootRecord::nuevo(Decision::Probando, id(), "0.3.0", "0.2.9", 11);
    let leido = BootRecord::parse(&r.format().unwrap()).unwrap();
    assert_eq!(leido, r);
    assert_eq!(leido.dir, id().dir());
}

#[test]
fn la_decision_manda_sobre_la_version_anunciada() {
    let probando = BootRecord::nuevo(Decision::Probando, id(), "0.3.0", "0.2.9", 1);
    assert_eq!(probando.version_efectiva(), "0.3.0");
    let revertido = BootRecord::nuevo(Decision::Revertido, id(), "0.3.0", "0.2.9", 2);
    assert_eq!(revertido.version_efectiva(), "0.2.9");
    let armado = BootRecord::nuevo(Decision::Armado, id(), "0.3.0", "0.2.9", 3);
    assert_eq!(armado.version_efectiva(), "0.2.9");
}

// ── Diario ───────────────────────────────────────────────────────────────

#[test]
fn diario_roundtrip_con_inventario() {
    let j = diario(TxnState::Armado);
    let leido = Journal::parse(&j.format()).unwrap();
    assert_eq!(leido, j);
    assert_eq!(leido.entradas.len(), 3);
    assert!(leido.validate().is_ok());
}

#[test]
fn diario_admite_rutas_con_espacios() {
    let mut j = diario(TxnState::Armado);
    j.entradas[0].path = "etc/con espacio.conf".into();
    let leido = Journal::parse(&j.format()).unwrap();
    assert_eq!(leido.entradas[0].path, "etc/con espacio.conf");
}

#[test]
fn diario_elige_la_copia_buena() {
    let a = diario(TxnState::Aplicando).format();
    let mut b = diario(TxnState::Probando);
    b.seq = 5;
    let mut rota = b.format();
    rota[80] ^= 0x01;
    assert_eq!(
        Journal::pick(&[&a[..], &rota[..]]).unwrap().estado,
        TxnState::Aplicando
    );
}

#[test]
fn diario_armado_exige_respaldo_de_lo_que_reemplaza() {
    let mut j = diario(TxnState::Armado);
    j.entradas[0].respaldo = None;
    assert_eq!(
        j.validate(),
        Err(JournalError::SinRespaldo("bin/sosh".into()))
    );
    // Antes de armar todavía es un diario legítimo: no se ha tocado nada.
    j.estado = TxnState::Descargando;
    assert!(j.validate().is_ok());
}

#[test]
fn diario_armado_exige_el_kernel_nuevo_bien_formado() {
    // El nuevo siempre se conoce: lo declara el manifiesto.
    let mut j = diario(TxnState::Armado);
    j.kernel_nuevo = None;
    assert_eq!(j.validate(), Err(JournalError::SinKernel));

    // El anterior puede **no constar** —en una máquina recién instalada nadie
    // ha anotado su hash— pero no puede estar a medias: un hash mal formado
    // hace ilegible el diario entero, y entonces la operación aparece como
    // «armada sin diario», que no dice qué falló.
    let mut j = diario(TxnState::Armado);
    j.kernel_anterior = None;
    assert!(j.validate().is_ok(), "ausente vale: lo respalda SOSOKRN.MET");

    let mut j = diario(TxnState::Armado);
    j.kernel_anterior = Some(Contenido { size: 10, hash: "no-es-un-hash".into() });
    assert_eq!(j.validate(), Err(JournalError::SinKernel));
}

#[test]
fn diario_rechaza_rutas_peligrosas_y_duplicadas() {
    for mala in ["/etc/passwd", "../etc/passwd", "bin//sosh", "a\\b", ""] {
        let mut j = diario(TxnState::Armado);
        j.entradas[0].path = mala.into();
        assert_eq!(
            j.validate(),
            Err(JournalError::RutaInvalida(mala.into())),
            "ruta {mala:?}"
        );
    }
    let mut j = diario(TxnState::Armado);
    j.entradas[1].path = j.entradas[0].path.clone();
    j.entradas[1].accion = Accion::Reemplazar;
    j.entradas[1].respaldo = contenido(10, b'a');
    assert!(matches!(j.validate(), Err(JournalError::RutaDuplicada(_))));
}

#[test]
fn progreso_marca_lo_que_falta_por_hacer() {
    let mut j = diario(TxnState::Aplicando);
    j.entradas[0].progreso = Progreso::Aplicado;
    assert_eq!(j.pendientes_aplicar().count(), 2);
    assert_eq!(j.pendientes_restaurar().count(), 1);
    assert_eq!(
        j.pendientes_restaurar().next().unwrap().path,
        "bin/sosh"
    );
}

#[test]
fn diario_roto_se_distingue_de_ausente() {
    let mut bytes = diario(TxnState::Probando).format();
    bytes[10] ^= 0xff;
    assert!(matches!(
        Journal::parse(&bytes),
        Err(JournalError::Registro(_))
    ));
    assert_eq!(
        Journal::pick(&[&[][..]]),
        Err(JournalError::Registro(RecordError::Vacia))
    );
}

#[test]
fn id_es_el_hash_del_manifiesto_no_la_version() {
    let a = TxnId::from_manifest(b"SOSOREL v1\nversion=0.3.0\nbuild=a\n");
    let b = TxnId::from_manifest(b"SOSOREL v1\nversion=0.3.0\nbuild=b\n");
    assert_ne!(a, b, "dos builds de la misma versión no son la misma operación");
    assert_eq!(TxnId::from_hex(&a.to_hex()), Some(a));
    assert_eq!(a.dir().len(), 16);
    assert_eq!(TxnId::from_hex("no-es-hex"), None);
}

#[test]
fn suelo_roundtrip_y_monotonia() {
    let mut r = BootRecord::nuevo(Decision::Confirmado, id(), "0.5.0", "0.4.0", 11);
    assert!(r.version_minima.is_none());
    r.elevar_suelo("0.5.0").unwrap();
    assert_eq!(BootRecord::parse(&r.format().unwrap()).unwrap(), r);
    assert!(!r.permite_version("0.4.9"));
    assert!(r.permite_version("0.5.0"));
    assert!(r.elevar_suelo("0.4.9").is_err());
    assert!(r.elevar_suelo("0.5.0-rc1").is_err());
    assert_eq!(r.version_minima.as_deref(), Some("0.5.0"));
    r.elevar_suelo("0.6.0").unwrap();
    assert_eq!(r.version_minima.as_deref(), Some("0.6.0"));
}

#[test]
fn rescate_respeta_suelo_y_lo_conserva() {
    use soso_update_core::txn::rescate::{planear, Plan, Sin};
    let mut r = BootRecord::nuevo(Decision::Confirmado, id(), "0.6.0", "0.5.0", 11)
        .con_punto(id());
    r.elevar_suelo("0.5.0").unwrap();
    match planear(&r) {
        Plan::Pedir { registro, .. } => assert_eq!(registro.version_minima, r.version_minima),
        other => panic!("rescate inesperado: {other:?}"),
    }
    r.elevar_suelo("0.6.0").unwrap();
    assert_eq!(planear(&r), Plan::No(Sin::BajoSuelo));
}

#[test]
fn suelo_no_desaparece_entre_ranuras() {
    let mut viejo = BootRecord::nuevo(Decision::Confirmado, id(), "0.5.0", "0.4.0", 8);
    viejo.elevar_suelo("0.5.0").unwrap();
    let mut fichero = vec![0u8; BOOTREC_SIZE];
    let off = viejo.ranura() * SLOT_SIZE;
    fichero[off..off+SLOT_SIZE].copy_from_slice(&viejo.format().unwrap());
    let mut nuevo = BootRecord::nuevo(Decision::Armado, id(), "0.6.0", "0.5.0", 9);
    let off = nuevo.ranura() * SLOT_SIZE;
    fichero[off..off+SLOT_SIZE].copy_from_slice(&nuevo.format().unwrap());
    assert_eq!(BootRecord::pick(&fichero), Err(BootRecError::SueloInvalido));
    nuevo.elevar_suelo("0.4.0").unwrap();
    fichero[off..off+SLOT_SIZE].copy_from_slice(&nuevo.format().unwrap());
    assert_eq!(BootRecord::pick(&fichero), Err(BootRecError::SueloInvalido));
    nuevo.elevar_suelo("0.5.0").unwrap();
    fichero[off..off+SLOT_SIZE].copy_from_slice(&nuevo.format().unwrap());
    assert_eq!(BootRecord::pick(&fichero).unwrap(), nuevo);
    fichero[off+30] ^= 1;
    assert_eq!(BootRecord::pick(&fichero).unwrap(), viejo);
}

#[test]
fn registro_futuro_valido_no_autoriza_fallback() {
    let mut fichero = vec![0u8; BOOTREC_SIZE];
    let viejo = BootRecord::nuevo(Decision::Confirmado, id(), "0.5.0", "0.4.0", 8);
    fichero[..SLOT_SIZE].copy_from_slice(&viejo.format().unwrap());
    let futuro = record::frame_slot(MAGIC, 99, 9, "", SLOT_SIZE).unwrap();
    fichero[SLOT_SIZE..2*SLOT_SIZE].copy_from_slice(&futuro);
    assert_eq!(BootRecord::pick(&fichero),
        Err(BootRecError::Registro(RecordError::FormatoDesconocido(99))));
    assert!(BootRecord::pick(&fichero[..SLOT_SIZE]).is_err());
}

#[test]
fn preparar_suelo_exige_release_estable_y_no_reduce() {
    let r = BootRecord::nuevo(Decision::Confirmado, id(), "0.5.0", "0.4.0", 11);
    assert!(r.preparar_suelo("0.4.0", "0.4.0").is_err());
    assert!(r.preparar_suelo("0.5.0", "0.6.0").is_err());
    let next = r.preparar_suelo("0.5.0", "0.5.0").unwrap();
    assert_eq!(next.seq, 12);
    assert_eq!(next.version_minima.as_deref(), Some("0.5.0"));
    assert_eq!(next.preparar_suelo("0.5.0", "0.5.0").unwrap(), next);
    assert!(next.preparar_suelo("0.5.0", "0.4.0").is_err());
    for decision in [Decision::Armado, Decision::Probando, Decision::Revertir,
        Decision::Rescatar, Decision::RestauradoAPrueba] {
        let pending = BootRecord::nuevo(decision, id(), "0.5.0", "0.5.0", 11);
        assert!(pending.preparar_suelo("0.5.0", "0.5.0").is_err());
    }
    let mut exhausted = r.clone();
    exhausted.seq = u64::MAX;
    assert!(exhausted.preparar_suelo("0.5.0", "0.5.0").is_err());
}

#[test]
fn publicacion_valida_sucesor_y_preserva_suelo() {
    let r = BootRecord::nuevo(Decision::Confirmado, id(), "0.5.0", "0.4.0", 8);
    let mut fichero = vec![0u8; BOOTREC_SIZE];
    let off = r.ranura() * SLOT_SIZE;
    fichero[off..off+SLOT_SIZE].copy_from_slice(&r.format().unwrap());
    let next = r.preparar_suelo("0.5.0", "0.5.0").unwrap();
    let off = next.ranura() * SLOT_SIZE;
    let bytes = next.format().unwrap();
    assert_eq!(BootRecord::validar_publicacion(&fichero, off, &bytes).unwrap(), next);
    assert!(BootRecord::validar_publicacion(&fichero, 0, &bytes).is_err());
    assert!(BootRecord::validar_publicacion(&fichero, off, &bytes[..512]).is_err());
    fichero[off..off+SLOT_SIZE].copy_from_slice(&bytes);
    assert!(BootRecord::validar_publicacion(&fichero, off, &bytes).is_err());
    let mut ota = BootRecord::nuevo(Decision::Armado, id(), "0.6.0", "0.5.0", 10);
    let off = ota.ranura() * SLOT_SIZE;
    assert!(BootRecord::validar_publicacion(&fichero, off, &ota.format().unwrap()).is_err());
    ota.elevar_suelo("0.5.0").unwrap();
    assert!(BootRecord::validar_publicacion(&fichero, off, &ota.format().unwrap()).is_ok());
    ota.version_nueva = "0.4.9".into();
    assert!(BootRecord::validar_publicacion(&fichero, off, &ota.format().unwrap()).is_err());
    let mut skipped = ota.clone();
    skipped.seq = 13;
    skipped.version_nueva = "0.6.0".into();
    assert!(BootRecord::validar_publicacion(&fichero, skipped.ranura()*SLOT_SIZE, &skipped.format().unwrap()).is_err());
}

#[test]
fn elevar_suelo_no_puede_cambiar_una_transaccion() {
    let r = BootRecord::nuevo(Decision::Confirmado, id(), "0.5.0", "0.4.0", 8);
    let mut raw = vec![0u8; BOOTREC_SIZE];
    let off = r.ranura() * SLOT_SIZE;
    raw[off..off+SLOT_SIZE].copy_from_slice(&r.format().unwrap());
    let mut next = r.preparar_suelo("0.5.0", "0.5.0").unwrap();
    let off = next.ranura() * SLOT_SIZE;
    assert!(BootRecord::validar_publicacion(&raw, off, &next.format().unwrap()).is_ok());
    next.version_nueva = "0.6.0".into();
    assert!(BootRecord::validar_publicacion(&raw, off, &next.format().unwrap()).is_err());
    next.version_nueva = "0.5.0".into();
    next.decision = Decision::Armado;
    assert!(BootRecord::validar_publicacion(&raw, off, &next.format().unwrap()).is_err());
    let mut first = BootRecord::nuevo(Decision::Idle, id(), "0.5.0", "0.5.0", 1);
    first.elevar_suelo("0.5.0").unwrap();
    assert!(BootRecord::validar_publicacion(&vec![0; BOOTREC_SIZE],
        first.ranura()*SLOT_SIZE, &first.format().unwrap()).is_err());
}
