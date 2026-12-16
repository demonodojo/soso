// Shared acceptance fixture: keep host parser assertions and guest OCI coverage aligned.
use socker_core::compose::{parsear, parsear_archivos_seleccionados};

const YAML: &str = include_str!("fixtures/alpine-compose.yaml");

#[test]
fn alpine_project_default_and_profile() {
    let p = parsear(YAML, "ignored", None).unwrap();
    assert_eq!(p.nombre, "alpine-compose");
    assert_eq!(p.servicios.iter().map(|s| s.nombre.as_str()).collect::<Vec<_>>(), ["writer", "reader"]);
    assert_eq!(p.servicios[1].esperar_salud, ["writer"]);
    assert_eq!(p.servicios[0].volumenes, p.servicios[1].volumenes);
    assert_eq!(p.volumenes[0].nombre, "alpine-compose-data");
    let p = parsear_archivos_seleccionados(&[YAML], "ignored", None, "", "", &["debug"], &[], |_| Ok(None)).unwrap();
    assert_eq!(p.servicios.len(), 3);
    assert_eq!(p.servicios[2].nombre, "tools");
}

#[test]
fn alpine_project_overlay_and_failure() {
    let override_ = "services:\n  reader:\n    environment:\n      MODE: production\n";
    let p = parsear_archivos_seleccionados(&[YAML, override_], "ignored", None, "", "", &[], &[], |_| Ok(None)).unwrap();
    assert_eq!(p.servicios[1].entorno, ["MODE=production"]);
    let jobs = YAML.replace("condition: service_healthy", "condition: service_completed_successfully");
    let p = parsear(&jobs, "ignored", None).unwrap();
    assert_eq!(p.servicios[1].esperar_exito, ["writer"]);
    assert!(p.servicios[1].esperar_salud.is_empty());
    let bad = jobs.replace("  writer:", "  writer:\n    restart: always");
    assert!(parsear(&bad, "ignored", None).is_err());
}
