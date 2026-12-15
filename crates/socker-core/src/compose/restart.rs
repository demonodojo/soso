//! Restart policy and retry state for the Compose supervisor.
//! This module does not enable new YAML policies by itself. A caller must
//! have an authoritative exit status and persist the desired running state.
use alloc::{format, string::String};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Politica {
    No,
    Always,
    OnFailure { max_retries: Option<u32> },
    UnlessStopped,
}

impl Politica {
    pub fn parse(texto: &str) -> Result<Self, String> {
        match texto {
            "no" => Ok(Self::No),
            "always" => Ok(Self::Always),
            "unless-stopped" => Ok(Self::UnlessStopped),
            "on-failure" => Ok(Self::OnFailure { max_retries: None }),
            _ => {
                let n = texto.strip_prefix("on-failure:")
                    .ok_or("restart: política no admitida")?;
                if n.is_empty() || !n.bytes().all(|b| b.is_ascii_digit()) {
                    return Err("restart: número de reintentos no válido".into());
                }
                let n = n.parse::<u32>().map_err(|_| "restart: número de reintentos fuera de rango")?;
                // Docker's zero retry limit means no limit.
                Ok(Self::OnFailure { max_retries: (n != 0).then_some(n) })
            }
        }
    }

    pub fn texto(self) -> String {
        match self {
            Self::No => "no".into(),
            Self::Always => "always".into(),
            Self::UnlessStopped => "unless-stopped".into(),
            Self::OnFailure { max_retries: None } => "on-failure".into(),
            Self::OnFailure { max_retries: Some(n) } => format!("on-failure:{n}"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Salida {
    Codigo(u8),
    Senal(u8),
    Desconocida,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Deseo {
    EnMarcha,
    ParadoManual,
}

impl Deseo {
    pub fn texto(self) -> &'static str {
        match self {
            Self::EnMarcha => "running\n",
            Self::ParadoManual => "stopped\n",
        }
    }

    pub fn parse(texto: &str) -> Result<Self, String> {
        match texto {
            "running\n" => Ok(Self::EnMarcha),
            "stopped\n" => Ok(Self::ParadoManual),
            _ => Err("estado de reinicio no válido".into()),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    Detener,
    Reintentar,
    EstadoDesconocido,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reintentos {
    realizados: u32,
    demora_ms: u64,
}

impl Default for Reintentos {
    fn default() -> Self {
        Self { realizados: 0, demora_ms: 500 }
    }
}

impl Reintentos {
    pub fn realizados(&self) -> u32 { self.realizados }

    pub fn decidir(&self, politica: Politica, deseo: Deseo, salida: Salida) -> Decision {
        if deseo == Deseo::ParadoManual || politica == Politica::No {
            return Decision::Detener;
        }
        match politica {
            Politica::No => Decision::Detener,
            Politica::Always | Politica::UnlessStopped => Decision::Reintentar,
            Politica::OnFailure { max_retries } => {
                if max_retries.is_some_and(|n| self.realizados >= n) {
                    return Decision::Detener;
                }
                match salida {
                    Salida::Codigo(0) => Decision::Detener,
                    Salida::Codigo(_) | Salida::Senal(_) => Decision::Reintentar,
                    Salida::Desconocida => Decision::EstadoDesconocido,
                }
            }
        }
    }

    /// Call only after a restart has been admitted under the project lock.
    /// The caller must not charge retries while waiting for the lock.
    pub fn consumir(&mut self) -> u64 {
        let demora = self.demora_ms;
        self.realizados = self.realizados.saturating_add(1);
        self.demora_ms = self.demora_ms.saturating_mul(2).min(30_000);
        demora
    }

    /// A stable run resets backoff, but not the finite retry budget.
    pub fn observar_ejecucion(&mut self, duracion_ms: u64) {
        if duracion_ms >= 10_000 {
            self.demora_ms = 500;
        }
    }

    /// Recovery on host startup is distinct from restarting a failed process.
    /// on-failure must not be started merely because the host rebooted.
    pub fn recuperar_en_arranque(politica: Politica, deseo: Deseo) -> bool {
        match politica {
            Politica::Always => true,
            Politica::UnlessStopped => deseo == Deseo::EnMarcha,
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn politicas_validas_e_invalidas() {
        for s in ["no", "always", "unless-stopped", "on-failure", "on-failure:3"] {
            assert_eq!(Politica::parse(s).unwrap().texto(), s);
        }
        assert_eq!(Politica::parse("on-failure:0"), Ok(Politica::OnFailure { max_retries: None }));
        for s in ["", "on-failure:", "on-failure:-1", "on-failure:+1", "on-failure:4294967296", "unless-stopped:2", "Always"] {
            assert!(Politica::parse(s).is_err(), "{s}");
        }
    }

    #[test]
    fn fallos_reintentos_y_salida_desconocida() {
        let p = Politica::parse("on-failure:2").unwrap();
        let mut r = Reintentos::default();
        let decidir = |r: &Reintentos, s| r.decidir(p, Deseo::EnMarcha, s);
        assert_eq!(decidir(&r, Salida::Codigo(0)), Decision::Detener);
        assert_eq!(decidir(&r, Salida::Desconocida), Decision::EstadoDesconocido);
        assert_eq!(decidir(&r, Salida::Codigo(1)), Decision::Reintentar);
        assert_eq!(r.consumir(), 500);
        assert_eq!(decidir(&r, Salida::Senal(9)), Decision::Reintentar);
        assert_eq!(r.consumir(), 1000);
        r.observar_ejecucion(10_000);
        assert_eq!(decidir(&r, Salida::Codigo(1)), Decision::Detener);
        assert_eq!(r.realizados(), 2);
    }

    #[test]
    fn parada_manual_y_reinicio_host() {
        for p in [Politica::Always, Politica::UnlessStopped, Politica::OnFailure { max_retries: None }] {
            assert_eq!(Reintentos::default().decidir(p, Deseo::ParadoManual, Salida::Codigo(1)), Decision::Detener);
        }
        assert!(Reintentos::recuperar_en_arranque(Politica::Always, Deseo::ParadoManual));
        assert!(!Reintentos::recuperar_en_arranque(Politica::UnlessStopped, Deseo::ParadoManual));
        assert!(Reintentos::recuperar_en_arranque(Politica::UnlessStopped, Deseo::EnMarcha));
        assert!(!Reintentos::recuperar_en_arranque(Politica::OnFailure { max_retries: None }, Deseo::EnMarcha));
        for d in [Deseo::EnMarcha, Deseo::ParadoManual] {
            assert_eq!(Deseo::parse(d.texto()), Ok(d));
        }
        assert!(Deseo::parse("unknown\n").is_err());
    }

    #[test]
    fn backoff_acotado() {
        let mut r = Reintentos::default();
        for _ in 0..100 { assert!(r.consumir() <= 30_000); }
        assert_eq!(r.consumir(), 30_000);
        r.observar_ejecucion(10_000);
        assert_eq!(r.consumir(), 500);
    }
}
