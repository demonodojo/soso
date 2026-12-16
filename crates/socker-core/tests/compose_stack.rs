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
    assert_eq!(web.udp, [(18080, 8081)]);
    assert_eq!(worker.volumenes.len(), 2);
    assert!(worker.volumenes.iter().any(|(v, t)| v == "stack-cache" && t == "/cache"));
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
            .env_remove("COMPOSE_FILE").env_remove("COMPOSE_ENV_FILES")
            .env("COMPOSE_DISABLE_ENV_FILE", "1")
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
            assert_eq!(d["depends_on"].as_object().map_or(0, |deps| deps.len()), s.depende.len());
            assert_eq!(d["volumes"].as_array().map_or(0, Vec::len), s.volumenes.len());
            assert_eq!(d["ports"].as_array().map_or(0, Vec::len), s.tcp.len() + s.udp.len());
            for dep in &s.depende {
                let condition = if s.esperar_salud.contains(dep) { "service_healthy" } else { "service_started" };
                assert_eq!(d["depends_on"][dep.as_str()]["condition"], condition);
            }
            for (protocol, ports) in [("tcp", &s.tcp), ("udp", &s.udp)] {
                for &(host, target) in ports {
                    let published = host.to_string();
                    assert!(d["ports"].as_array().unwrap().iter().any(|port| {
                        port["protocol"].as_str() == Some(protocol)
                            && port["published"].as_str() == Some(published.as_str())
                            && port["target"].as_u64() == Some(u64::from(target))
                    }), "{}: {host}:{target}/{protocol}", s.nombre);
                }
            }
            for (volume, target) in &s.volumenes {
                let mount = d["volumes"].as_array().unwrap().iter()
                    .find(|m| m["target"].as_str() == Some(target.as_str()))
                    .unwrap_or_else(|| panic!("{}: missing mount {target}", s.nombre));
                assert_eq!(mount["type"], "volume");
                assert_eq!(mount["source"], volume.strip_prefix("stack-").unwrap());
                assert_eq!(mount["target"].as_str(), Some(target.as_str()));
                assert_eq!(mount["read_only"].as_bool().unwrap_or(false), s.volumenes_ro.contains(volume));
            }
        }
        let db = p.servicios.iter().find(|s| s.nombre == "db").unwrap();
        let health = db.salud.as_ref().unwrap();
        let check = &services["db"]["healthcheck"];
        let mut probe = vec!["CMD"];
        probe.extend(health.comando.iter().map(String::as_str));
        assert_eq!(check["test"], serde_json::json!(probe));
        assert_eq!(check["retries"].as_u64(), Some(u64::from(health.intentos)));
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

#[test]
fn no_deps_reads_only_target_inputs() {
    use socker_core::compose::{parsear_seleccion, Seleccion};
    let yaml = r#"services:
  db:
    image: minima
    env_file: db.env
    volumes: [store:/db]
  job:
    image: minima
    env_file: job.env
    depends_on:
      db:
        condition: service_healthy
volumes:
  store: {}
"#;
    let mut reads = Vec::new();
    let p = parsear_seleccion(&[yaml], "demo", None, "", "", &[], Seleccion::Solo("job"), |path| {
        reads.push(path.to_owned());
        Ok(Some("MODE=task".into()))
    }).unwrap();
    assert_eq!(reads, ["job.env"]);
    assert_eq!(p.servicios.len(), 1);
    assert_eq!(p.servicios[0].entorno, ["MODE=task"]);
    assert!(p.servicios[0].depende.is_empty());
    assert!(p.servicios[0].esperar_salud.is_empty());
    assert!(p.volumenes.is_empty());
    assert!(parsear_seleccion(&[yaml], "demo", None, "", "", &[], Seleccion::Solo("missing"),
        |_| panic!("unknown target must not read any files")).is_err());
}
