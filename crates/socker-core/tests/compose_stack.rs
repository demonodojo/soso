use socker_core::compose::{parsear_archivos_seleccionados, Proyecto};
use std::process::Command;

const STACK: &str = include_str!("fixtures/stack.yaml");

fn stack(profiles: &[&str]) -> Proyecto {
    parsear_archivos_seleccionados(&[STACK], "ignored", None, "", "", profiles, &[], |_| Ok(None)).unwrap()
}

#[test]
fn web_worker_and_database() {
    let base = stack(&[]);
    assert_eq!(base.servicios.len(), 2);
    assert_eq!(base.perfiles, ["jobs"]);
    let p = stack(&["jobs"]);
    assert_eq!(p.servicios.len(), 3);
    let web = p.servicios.iter().find(|s| s.nombre == "web").unwrap();
    let worker = p.servicios.iter().find(|s| s.nombre == "worker").unwrap();
    assert_eq!(web.tcp, [(18080, 8080)]);
    assert_eq!(web.esperar_salud, ["db"]);
    assert_eq!(worker.volumenes_ro, ["stack-data"]);
    assert_eq!(worker.redes, ["stack:backend"]);
}

// docker compose config is offline. No daemon, image pull or guest required.
#[test]
#[ignore = "requires Docker Compose v2"]
fn docker_normalized_stack() {
    for profiles in [&[][..], &["jobs"][..]] {
        let p = stack(profiles);
        let mut cmd = Command::new("docker");
        cmd.env_remove("COMPOSE_PROFILES").env_remove("COMPOSE_PROJECT_NAME")
            .args(["compose", "-p", "stack", "-f", concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/stack.yaml")]);
        for profile in profiles { cmd.args(["--profile", *profile]); }
        let out = cmd.args(["config", "--format", "json"]).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let model: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        let services = model["services"].as_object().unwrap();
        assert_eq!(services.len(), p.servicios.len());
        for s in &p.servicios {
            let d = services.get(s.nombre.as_str()).unwrap();
            assert_eq!(d["image"].as_str(), Some(s.imagen.as_str()));
            assert_eq!(d["command"], serde_json::json!(&s.comando));
            let networks = d["networks"].as_object().unwrap();
            assert_eq!(networks.len(), s.redes.len());
            for n in &s.redes { assert!(networks.contains_key(n.split_once(':').unwrap().1)); }
            for dep in &s.depende {
                let condition = if s.esperar_salud.contains(dep) { "service_healthy" } else { "service_started" };
                assert_eq!(d["depends_on"][dep.as_str()]["condition"], condition);
            }
            for (i, (volume, target)) in s.volumenes.iter().enumerate() {
                let mount = &d["volumes"][i];
                assert_eq!(mount["source"], volume.strip_prefix("stack-").unwrap());
                assert_eq!(mount["target"].as_str(), Some(target.as_str()));
                assert_eq!(mount["read_only"].as_bool().unwrap_or(false), s.volumenes_ro.contains(volume));
            }
        }
        assert_eq!(services["web"]["ports"][0]["published"], "18080");
        assert_eq!(services["web"]["ports"][0]["target"], 8080);
    }
}

#[test]
fn explicit_exports_are_read_only_and_service_scoped() {
    use socker_core::compose::parsear;
    let yaml = r#"services:
  app:
    image: minima
    volumes:
      - type: bind
        source: /var/socker-bind/data
        target: /data
        read_only: true
    secrets: [token]
    configs: [settings]
  peer:
    image: minima
secrets:
  token:
    file: ./private/token
configs:
  settings:
    file: settings.txt
"#;
    let p = parsear(yaml, "demo", None).unwrap();
    let app = p.servicios.iter().find(|s| s.nombre == "app").unwrap();
    assert_eq!(app.archivos_ro[0], ("private/token".into(), "/run/secrets/token".into()));
    assert_eq!(app.archivos_ro[1].1, "/settings");
    assert!(app.binds[0].solo_lectura);
    assert!(p.servicios.iter().find(|s| s.nombre == "peer").unwrap().archivos_ro.is_empty());
    for (old, new) in [
        ("read_only: true", "read_only: false"),
        ("/var/socker-bind/data", "/etc"),
        ("target: /data", "target: /run"),
        ("./private/token", "../token"),
        ("file: settings.txt", "external: true"),
    ] {
        assert!(parsear(&yaml.replace(old, new), "demo", None).is_err(), "{new}");
    }
}

#[test]
fn overlay_replaces_entrypoint_and_preserves_command() {
    let base = "services:\n  app:\n    image: minima\n    entrypoint: [echo, old]\n    command: [hello]\n";
    for (replacement, expected) in [("[echo, new]", Some(vec!["echo".to_owned(), "new".to_owned()])),
                                    ("[]", Some(vec![])), ("null", None)] {
        let extra = format!("services:\n  app:\n    entrypoint: {replacement}\n");
        let p = parsear_archivos_seleccionados(&[base, &extra], "demo", None, "", "", &[], &[], |_| Ok(None)).unwrap();
        assert_eq!(p.servicios[0].entrypoint, expected);
        assert_eq!(p.servicios[0].comando, ["hello"]);
    }
}
