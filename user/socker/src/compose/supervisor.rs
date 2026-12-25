//! C13 y C14. Un vigilante por servicio, independiente de la sesión SSH.
//! La orden de parada retira su permiso antes de matar el grupo de servicio.
use super::*;
use core_::compose::Salud;
use core_::compose::restart::{Decision, Deseo, Intento, Reintentos, Salida};

fn archivo(s: &Servicio, clave: &str) -> String {
    format!("{}/{}", core_::estado(&s.contenedor), clave)
}

fn leer_texto(s: &Servicio, clave: &str) -> Option<String> {
    String::from_utf8(leer(&archivo(s, clave))?).ok()
}

pub(super) fn guardar_deseo(s: &Servicio, deseo: Deseo) -> Result<(), String> {
    let intento = Intento { boot: boot_id()?, deseo };
    escribir_estado_atomico(&archivo(s, "deseo-reinicio"), intento.texto().as_bytes())
}

pub(super) fn intento(s: &Servicio) -> Result<Option<Intento>, String> {
    let ruta = archivo(s, "deseo-reinicio");
    if !existe(&ruta) { return Ok(None); }
    let texto = leer_texto(s, "deseo-reinicio").ok_or("no se pudo leer intención de reinicio")?;
    // Legacy intent lacks boot identity. It is not a recovery authorization.
    if Deseo::parse(&texto).is_ok() { return Ok(None); }
    Intento::parse(&texto).map(Some)
}

fn deseo(s: &Servicio) -> Result<Deseo, String> {
    let i = intento(s)?.ok_or("falta estado de reinicio con identidad de arranque")?;
    if i.boot != boot_id()? { return Err("intención de otro arranque".into()); }
    Ok(i.deseo)
}

fn vigente(s: &Servicio) -> bool {
    leer_pid_arranque(&archivo(s, "vigilar")) == Some(sys::getpid() as u64)
        && deseo(s) == Ok(Deseo::EnMarcha)
}

fn vigilante(s: &Servicio) -> Option<i64> {
    let pid = leer_pid_arranque(&archivo(s, "vigilar"))? as i64;
    (pid > 1 && sys::kill(pid, abi::SIGPROBE) >= 0).then_some(pid)
}

pub(super) fn estado_salud(s: &Servicio, pid: i64) -> String {
    if vigilante(s).is_none() {
        return "sin supervisor".into();
    }
    let estado = leer_texto(s, "salud").unwrap_or_default();
    estado
        .strip_prefix(&format!("{pid} "))
        .unwrap_or("starting")
        .into()
}

pub(super) fn cancelar(s: &Servicio) -> Result<(), String> {
    let pid = vigilante(s);
    let ruta = archivo(s, "vigilar");
    if existe(&ruta) && sys::unlink(&ruta) < 0 {
        return Err(format!("no se pudo retirar {ruta}"));
    }
    if let Some(pid) = pid {
        let fin = sys::uptime_ms() + 3000;
        while sys::kill(pid, abi::SIGPROBE) >= 0 {
            if sys::uptime_ms() >= fin {
                return Err(format!("el supervisor de {} no responde", s.nombre));
            }
            sys::sleep_ms(25);
        }
    }
    let _ = sys::unlink(&archivo(s, "listo"));
    let _ = sys::unlink(&archivo(s, "salud"));
    Ok(())
}

impl Aplicacion<'_> {
    pub(super) fn supervisar(&self, s: &Servicio, iniciar: bool) -> Result<(), String> {
        // All new Compose launches need an authoritative parent to reap
        // their exit status, even without healthchecks or restart policies.
        // An existing unsupervised process cannot be adopted for wait status.
        if !iniciar && !s.reiniciar && s.salud.is_none() { return Ok(()); }
        if vigilante(s).is_some() {
            return if iniciar { Err("supervisor ya activo".into()) } else { Ok(()) };
        }
        if iniciar {
            let _ = sys::unlink(&archivo(s, "salida"));
            let _ = sys::unlink(&archivo(s, "salida-final"));
            let _ = sys::unlink(&archivo(s, "listo"));
            println!("{}: arrancando «{}»", s.nombre, s.contenedor);
        }
        let mut args: Vec<&str> = alloc::vec!["/bin/socker", "compose"];
        if let Some(hash) = self.boot_hash { args.extend(["--boot-sha256", hash]); }
        for ruta in self.rutas {
            args.extend(["-f", ruta.as_str()]);
        }
        for ruta in self.dotenv_rutas {
            args.extend(["--env-file", ruta.as_str()]);
        }
        for perfil in self.perfiles {
            args.extend(["--profile", *perfil]);
        }
        let accion = if iniciar { "__arrancar" } else { "__vigilar" };
        args.extend(["-p", self.proyecto.nombre.as_str(), accion, s.nombre.as_str(), s.contenedor.as_str()]);
        args.extend(self.objetivos.iter().copied());
        // The supervisor re-parses the same files and interpolation environment.
        // Container environment still comes only from the effective service.
        let entorno: Vec<&str> = self.entorno.lines().filter(|v| v.contains('=')).collect();
        let fds = [
            abi::FD_CLOSED,
            abi::FD_CLOSED,
            abi::FD_SERIAL_TTY,
            abi::FD_KERNEL_LOG,
        ];
        // En SosoFS v12 el permiso no se hereda: el supervisor lanza y para
        // contenedores, así que se pide también para él.
        let _ = sys::cap_request(abi::CAP_CONTAINER_ADMIN);
        let pid = sys::spawn_io_full(args[0], &args, &entorno, fds);
        if pid < 0 {
            return Err(format!("supervisor: {}", errno_str(pid)));
        }
        let id = pid.to_string();
        if let Err(e) = registrar_pid_arranque(&archivo(s, "vigilar"), pid as u64) {
            let _ = sys::kill(pid, abi::SIGKILL);
            return Err(e);
        }
        // A supervisor that dies ends the wait at once. A live one may be slow:
        // on v12 each state file is its own disk transaction.
        let fin = sys::uptime_ms() + 60_000;
        let mut vivo = true;
        while sys::uptime_ms() < fin {
            // A short-lived service can complete before the parent observes
            // the acknowledgement. Check it before checking supervisor liveness.
            if leer_texto(s, "listo").as_deref() == Some(&id) {
                return Ok(());
            }
            if sys::kill(pid, abi::SIGPROBE) < 0 { vivo = false; break; }
            sys::sleep_ms(20);
        }
        cancelar(s)?;
        Err(if vivo { "el supervisor no respondió a tiempo" } else { "no arrancó el supervisor" }.into())
    }

    /// Wait for a terminal, authoritative status for this exact boot and
    /// seed. A missing PID or an adopted process is not a successful exit.
    pub(super) fn esperar_terminacion(&self, s: &Servicio, fin: Option<i64>) -> Result<u8, String> {
        loop {
            if !self.propio(s, false)? { return Err("wait: el contenedor desapareció".into()); }
            if fin.is_some_and(|t| sys::uptime_ms() >= t) {
                return Err(format!("{}: tiempo de espera agotado", s.contenedor));
            }
            if grupo_vivo(s)?.is_some() || (vigilante(s).is_some() && !existe(&archivo(s, "salida-final"))) {
                sys::sleep_ms(100);
                continue;
            }
            let Some(pid) = pid_registrado(&s.contenedor) else {
                return Err(format!("wait: {} sin PID de este arranque", s.contenedor));
            };
            let texto = leer_texto(s, "salida-final").ok_or("wait: salida final desconocida")?;
            let (registro, codigo) = texto.rsplit_once(' ').ok_or("wait: salida final inválida")?;
            let (boot, p) = registro.split_once(' ').ok_or("wait: salida final inválida")?;
            if boot.parse::<u64>().ok() != Some(boot_id()?) || p.parse::<u64>().ok() != Some(pid) {
                return Err("wait: salida de otro proceso o arranque".into());
            }
            return codigo.trim_end().parse::<u8>().map_err(|_| "wait: código inválido".into());
        }
    }

    pub(super) fn esperar_salud(&self, nombre: &str, instancias: &[Servicio]) -> Result<(), String> {
        let mut existe = false;
        for s in instancias.iter().filter(|s| s.nombre == nombre) {
            existe = true;
            self.esperar_salud_instancia(s)?;
        }
        if !existe { return Err("dependencia sin réplicas".into()); }
        Ok(())
    }

    fn esperar_salud_instancia(&self, s: &Servicio) -> Result<(), String> {
        if !self.propio(s, false)? { return Err("dependencia no creada".into()); }
        let nombre = &s.contenedor;
        let h = s.salud.as_ref().ok_or("dependencia sin healthcheck")?;
        let plazo = h
            .inicio
            .saturating_add((h.intervalo + h.timeout + 250).saturating_mul(h.intentos as u64))
            .saturating_add(5000);
        let inicio = sys::uptime_ms();
        while ((sys::uptime_ms() - inicio) as u64) < plazo {
            let Some(pid) = grupo_vivo(s)? else {
                // Initial startup may race the seed's registration or a
                // restart. Report its actual terminal state if available.
                if let Some(salida) = leer_texto(s, "salida") {
                    return Err(format!("la dependencia «{nombre}» terminó ({})", salida.trim()));
                }
                if vigilante(s).is_some() {
                    sys::sleep_ms(50);
                    continue;
                }
                break;
            };
            match estado_salud(s, pid).as_str() {
                "healthy" => return Ok(()),
                "starting" => {
                    sys::sleep_ms(50);
                }
                _ => break,
            }
        }
        Err(format!("la dependencia «{nombre}» no está sana"))
    }

    pub(super) fn vigilar(&self, nombre: &str, contenedor: &str, iniciar: bool) -> Result<(), String> {
        let instancia = self.existentes(false)?.into_iter()
            .find(|s| s.nombre == nombre && s.contenedor == contenedor)
            .ok_or("réplica desconocida o sin propiedad")?;
        let s = &instancia;
        let fin = sys::uptime_ms() + 10_000;
        while !vigente(s) {
            if sys::uptime_ms() >= fin {
                return Ok(());
            }
            sys::sleep_ms(20);
        }
        if !self.propio(s, true)? {
            return Ok(());
        }
        // The parent holds the Compose lock during initial launch. Only
        // the acknowledged supervisor may spawn the initial seed; later
        // restarts acquire the lock themselves.
        let mut semilla_propia = None;
        if iniciar {
            if grupo_vivo(s)?.is_some() || !vigente(s) {
                return Err("servicio ya activo o arranque cancelado".into());
            }
            arrancar(s)?;
            semilla_propia = pid_registrado(&s.contenedor);
        }
        escribir(&archivo(s, "listo"), sys::getpid().to_string().as_bytes())?;
        let mut anterior = None;
        let mut inicio = 0;
        let mut proxima = 0;
        let mut fallos = 0u32;
        let mut reintentos = Reintentos::default();
        let mut salida = Salida::Desconocida;
        let mut reintento = sys::uptime_ms() + reintentos.demora_actual() as i64;
        let mut estado = "starting";
        while vigente(s) {
            // Only a terminal event from our own seed is authoritative.
            // Health probes or an adopted, unrelated process never provide
            // a restart exit code.
            while let Ok(Some((pid, clase, codigo))) = sys::waitpid(-1, abi::WNOHANG) {
                if clase == abi::WAIT_EXIT && semilla_propia == Some(pid as u64) {
                    semilla_propia = None;
                    salida = Salida::Codigo(codigo as u8);
                    if vigente(s) {
                        escribir(&archivo(s, "salida"), format!("{pid} {codigo}\n").as_bytes())?;
                    }
                }
            }
            let ahora = sys::uptime_ms();
            let actual = grupo_vivo(s)?;
            if actual != anterior {
                anterior = actual;
                inicio = ahora;
                proxima = ahora;
                fallos = 0;
                estado = "starting";
                if actual.is_none() {
                    reintento = ahora + reintentos.demora_actual() as i64;
                }
            }
            if let Some(pid) = actual {
                reintentos.observar_ejecucion((ahora - inicio).max(0) as u64);
                if let Some(h) = &s.salud {
                    if ahora >= proxima {
                        let ok = sondear(s, pid, h);
                        let previo = estado;
                        if ok {
                            fallos = 0;
                            estado = "healthy";
                        } else if estado != "starting" || ahora - inicio >= h.inicio as i64 {
                            fallos = fallos.saturating_add(1);
                            if fallos >= h.intentos {
                                estado = "unhealthy";
                            }
                        }
                        if estado != previo && vigente(s) {
                            escribir(&archivo(s, "salud"), format!("{pid} {estado}").as_bytes())?;
                        }
                        proxima = sys::uptime_ms() + h.intervalo as i64;
                    }
                }
            } else if semilla_propia.is_some() {
                // The seed may have exited between WNOHANG and SIGPROBE.
                // Reap it on the next pass before deciding whether to retry.
            } else if reintentos.decidir(s.politica, deseo(s)?, salida) != Decision::Reintentar {
                // Publish only the terminal status of a seed we actually
                // reaped, and only after restart policy has declined retry.
                if let (Salida::Codigo(c), Some(pid)) = (salida, pid_registrado(&s.contenedor)) {
                    escribir_estado_atomico(&archivo(s, "salida-final"),
                        format!("{} {pid} {c}\n", boot_id()?).as_bytes())?;
                }
                return Ok(());
            } else if ahora >= reintento {
                // Nunca esperar al cerrojo que tiene stop mientras espera
                // nuestra salida. Revalidar la orden y propiedad bajo él.
                let fd = sys::open("/var/socker-compose.lock", abi::O_WRONLY);
                if fd >= 0 {
                    if sys::flock(fd as u64, abi::LOCK_EX | abi::LOCK_NB) >= 0
                        && vigente(s)
                        && self.propio(s, true)?
                        && grupo_vivo(s)?.is_none()
                    {
                        let _ = reintentos.consumir();
                        match arrancar(s) {
                            Ok(()) => {
                                semilla_propia = pid_registrado(&s.contenedor);
                                salida = Salida::Desconocida;
                            }
                            Err(e) => {
                                let _ = escribir(&archivo(s, "error-reinicio"), e.as_bytes());
                                // A launch failure consumes a retry but does
                                // not fabricate an exit code for a process.
                            }
                        }
                        reintento = sys::uptime_ms() + reintentos.demora_actual() as i64;
                    }
                    sys::close(fd as u64);
                }
            }
            sys::sleep_ms(100);
        }
        Ok(())
    }
}

fn sondear(s: &Servicio, semilla: i64, h: &Salud) -> bool {
    let args: Vec<_> = h.comando.iter().map(String::as_str).collect();
    // Una sonda puede escribir (por ejemplo cat). Drenar su salida sin
    // almacenarla evita tanto EBADF como el bloqueo al llenar la tubería.
    let Ok((lectura, escritura)) = sys::pipe() else {
        return false;
    };
    let fds = [abi::FD_CLOSED, escritura, escritura, abi::FD_KERNEL_LOG];
    let pid = entrar(&s.contenedor, semilla as u64, &args, fds, true);
    if pid < 0 {
        sys::close(escritura);
        sys::close(lectura);
        return false;
    }
    let mut buf = [0u8; 4096];
    let fin = sys::uptime_ms() + h.timeout as i64;
    let ok = loop {
        match sys::waitpid(pid, abi::WNOHANG) {
            Ok(Some((_, abi::WAIT_EXIT, c))) => break c == 0,
            Err(e) if e != -abi::EINTR => break false,
            _ => {}
        }
        if sys::uptime_ms() >= fin || !vigente(s) || sys::kill(semilla, abi::SIGPROBE) < 0 {
            break false;
        }
        let n = sys::read_timeout(lectura, &mut buf, 20);
        if n == 0 {
            sys::sleep_ms(5);
        }
    };
    let _ = sys::kill(-pid, abi::SIGKILL);
    sys::close(lectura);
    let _ = sys::waitpid(pid, 0);
    ok
}
