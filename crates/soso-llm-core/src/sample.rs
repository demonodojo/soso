//! Sampling de tokens: greedy (temp = 0) o nucleus top-p con temperatura.
//! RNG xorshift64* determinista (no hay fuente de tiempo en userspace).

use alloc::vec::Vec;

use crate::restriccion::Restriccion;

/// `top_k` con que nacen los muestreadores (0 = sin límite). Lo fija el servidor para imitar el muestreo por defecto de llama.cpp
/// con los modelos Qwen3.x (`--top-k 20`) cuando la petición no lo dice.
static TOP_K_DEFECTO: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

pub fn fijar_top_k_defecto(k: usize) {
    TOP_K_DEFECTO.store(k, core::sync::atomic::Ordering::Relaxed);
}

pub struct Sampler {
    pub temp: f32,
    pub top_p: f32,
    /// Sólo se consideran los `top_k` tokens más probables antes del núcleo top-p (0 = todos).
    pub top_k: usize,
    rng: u64,
    // buffers reutilizados entre tokens
    probs: Vec<f32>,
    idx: Vec<u32>,
}

impl Sampler {
    pub fn new(temp: f32, top_p: f32, seed: u64) -> Self {
        Self {
            temp,
            top_p: top_p.clamp(0.01, 1.0),
            top_k: TOP_K_DEFECTO.load(core::sync::atomic::Ordering::Relaxed),
            rng: seed | 1,
            probs: Vec::new(),
            idx: Vec::new(),
        }
    }

    pub fn greedy() -> Self {
        Self::new(0.0, 1.0, 1)
    }

    fn next_f32(&mut self) -> f32 {
        // xorshift64*
        let mut x = self.rng;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.rng = x;
        let r = x.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 40;
        r as f32 / (1u64 << 24) as f32
    }

    fn argmax(logits: &[f32]) -> u32 {
        logits
            .iter()
            .enumerate()
            .max_by(|(_, a), (_, b)| a.partial_cmp(b).unwrap_or(core::cmp::Ordering::Equal))
            .map(|(i, _)| i as u32)
            .unwrap_or(0)
    }

    pub fn sample(&mut self, logits: &[f32]) -> u32 {
        if self.temp <= 0.0 || logits.len() < 2 {
            return Self::argmax(logits);
        }
        let n = logits.len();
        self.probs.clear();
        self.probs.reserve(n);
        let max = logits.iter().copied().fold(f32::NEG_INFINITY, f32::max);
        let inv_t = 1.0 / self.temp;
        let mut sum = 0.0f32;
        for &l in logits {
            let p = libm::expf((l - max) * inv_t);
            self.probs.push(p);
            sum += p;
        }
        // Índices ordenados por probabilidad descendente, pero sólo los candidatos: los de probabilidad ≥ `umbral`
        // (relativa a la del máximo, que es 1). Todo lo que queda fuera es menos probable que cualquier candidato,
        // así que el prefijo ordenado es el mismo que ordenando el vocabulario entero; si los candidatos no llegan
        // a la masa del núcleo (o a `top_k`), se baja el umbral. Ordenar los 248 320 logits de Qwen3.6 en cada
        // token costaba ~10 ms, una sexta parte del token con el decode en la GPU.
        let limite = if self.top_k > 0 && self.top_k < n { self.top_k } else { n };
        let mut umbral = 1e-4f32;
        loop {
            self.idx.clear();
            if umbral > 0.0 {
                self.idx.extend((0..n as u32).filter(|&i| self.probs[i as usize] >= umbral));
            } else {
                self.idx.extend(0..n as u32);
            }
            let basta = if limite < n {
                self.idx.len() >= limite
            } else {
                let m: f32 = self.idx.iter().map(|&i| self.probs[i as usize]).sum();
                // Con holgura: la suma en otro orden redondea distinto.
                m >= self.top_p * sum * 1.0001
            };
            if basta || umbral == 0.0 {
                break;
            }
            umbral = if umbral < 1e-20 { 0.0 } else { umbral * 1e-4 };
        }
        let probs = &self.probs;
        self.idx.sort_unstable_by(|&a, &b| {
            probs[b as usize]
                .partial_cmp(&probs[a as usize])
                .unwrap_or(core::cmp::Ordering::Equal)
        });
        // top-k: sólo los `top_k` más probables; el núcleo se calcula sobre su masa
        let limite = limite.min(self.idx.len());
        if self.top_k > 0 && self.top_k < n {
            sum = self.idx[..limite].iter().map(|&i| self.probs[i as usize]).sum();
        }
        // núcleo: el prefijo más corto que acumula top_p de la masa
        let cutoff = self.top_p * sum;
        let mut mass = 0.0f32;
        let mut k = 0;
        for &i in &self.idx[..limite] {
            mass += self.probs[i as usize];
            k += 1;
            if mass >= cutoff {
                break;
            }
        }
        // muestrear dentro del núcleo
        let mut r = self.next_f32() * mass;
        for &i in &self.idx[..k] {
            r -= self.probs[i as usize];
            if r <= 0.0 {
                return i;
            }
        }
        self.idx[k - 1]
    }
}

/// Candidatos que se miran por logit descendente antes de barrer todo el vocabulario.
const CANDIDATOS_RAPIDOS: usize = 256;
/// Con temperatura: tokens permitidos que se reúnen (por probabilidad descendente) antes de elegir.
const PERMITIDOS_NUCLEO: usize = 64;

impl Sampler {
    /// Como [`sample`](Self::sample), pero sólo entre los tokens que `r` permite.
    ///
    /// Si la restricción no está [`activa`](Restriccion::activa) es exactamente `sample`. Si no permite ningún
    /// token (el autómata no tiene salida) se suelta con `abandonar` y se devuelve lo que habría salido sin
    /// restricción.
    ///
    /// - Greedy: el argmax si cabe; si no, el mejor de los [`CANDIDATOS_RAPIDOS`] primeros por logit; si no,
    ///   barrido completo por logit descendente.
    /// - Con temperatura: núcleo top-p calculado sobre los primeros [`PERMITIDOS_NUCLEO`] tokens permitidos
    ///   (por probabilidad descendente), renormalizado entre ellos.
    pub fn sample_restringido(&mut self, logits: &[f32], r: &mut dyn Restriccion) -> u32 {
        if !r.activa() {
            return self.sample(logits);
        }
        let libre = if self.temp <= 0.0 || logits.len() < 2 { Self::argmax(logits) } else { 0 };
        let elegido = if self.temp <= 0.0 || logits.len() < 2 {
            Self::greedy_restringido(logits, &*r)
        } else {
            self.nucleo_restringido(logits, &*r)
        };
        match elegido {
            Some(t) => t,
            None => {
                r.abandonar();
                if self.temp <= 0.0 || logits.len() < 2 {
                    libre
                } else {
                    self.sample(logits)
                }
            }
        }
    }

    fn greedy_restringido(logits: &[f32], r: &dyn Restriccion) -> Option<u32> {
        let a = Self::argmax(logits);
        if r.permite(a) {
            return Some(a);
        }
        let mut idx: Vec<u32> = (0..logits.len() as u32).collect();
        let por_logit = |a: &u32, b: &u32| {
            logits[*b as usize]
                .partial_cmp(&logits[*a as usize])
                .unwrap_or(core::cmp::Ordering::Equal)
        };
        let rapidos = CANDIDATOS_RAPIDOS.min(idx.len());
        if rapidos < idx.len() {
            idx.select_nth_unstable_by(rapidos - 1, por_logit);
        }
        idx[..rapidos].sort_unstable_by(por_logit);
        if let Some(&t) = idx[..rapidos].iter().find(|&&t| r.permite(t)) {
            return Some(t);
        }
        if rapidos == idx.len() {
            return None;
        }
        idx[rapidos..].sort_unstable_by(por_logit);
        idx[rapidos..].iter().copied().find(|&t| r.permite(t))
    }

    fn nucleo_restringido(&mut self, logits: &[f32], r: &dyn Restriccion) -> Option<u32> {
        let n = logits.len();
        let max = logits.iter().copied().fold(f32::NEG_INFINITY, f32::max);
        let inv_t = 1.0 / self.temp;
        self.probs.clear();
        self.probs.extend(logits.iter().map(|&l| libm::expf((l - max) * inv_t)));
        self.idx.clear();
        self.idx.extend(0..n as u32);
        let probs = &self.probs;
        self.idx.sort_unstable_by(|&a, &b| {
            probs[b as usize]
                .partial_cmp(&probs[a as usize])
                .unwrap_or(core::cmp::Ordering::Equal)
        });
        let mut permitidos: Vec<u32> = Vec::new();
        for &t in &self.idx {
            if r.permite(t) {
                permitidos.push(t);
                if permitidos.len() == PERMITIDOS_NUCLEO {
                    break;
                }
            }
        }
        if permitidos.is_empty() {
            return None;
        }
        let total: f32 = permitidos.iter().map(|&t| self.probs[t as usize]).sum();
        let corte = self.top_p * total;
        let mut masa = 0.0f32;
        let mut k = 0;
        for &t in &permitidos {
            masa += self.probs[t as usize];
            k += 1;
            if masa >= corte {
                break;
            }
        }
        let mut x = self.next_f32() * masa;
        for &t in &permitidos[..k] {
            x -= self.probs[t as usize];
            if x <= 0.0 {
                return Some(t);
            }
        }
        Some(permitidos[k - 1])
    }
}

#[cfg(test)]
#[cfg(feature = "std")]
mod tests {

    /// La de antes: ordena el vocabulario entero. `sample` sólo ordena candidatos y tiene que elegir lo mismo.
    fn muestra_ordenando_todo(s: &mut Sampler, logits: &[f32]) -> u32 {
        let n = logits.len();
        let max = logits.iter().copied().fold(f32::NEG_INFINITY, f32::max);
        let probs: alloc::vec::Vec<f32> = logits.iter().map(|&l| libm::expf((l - max) / s.temp)).collect();
        let mut sum: f32 = probs.iter().sum();
        let mut idx: alloc::vec::Vec<u32> = (0..n as u32).collect();
        idx.sort_by(|&a, &b| probs[b as usize].partial_cmp(&probs[a as usize]).unwrap().then(a.cmp(&b)));
        let limite = if s.top_k > 0 && s.top_k < n { s.top_k } else { n };
        if limite < n {
            sum = idx[..limite].iter().map(|&i| probs[i as usize]).sum();
        }
        let cutoff = s.top_p * sum;
        let (mut mass, mut k) = (0.0f32, 0);
        for &i in &idx[..limite] {
            mass += probs[i as usize];
            k += 1;
            if mass >= cutoff {
                break;
            }
        }
        let mut r = s.next_f32() * mass;
        for &i in &idx[..k] {
            r -= probs[i as usize];
            if r <= 0.0 {
                return i;
            }
        }
        idx[k - 1]
    }

    #[test]
    fn ordenar_solo_candidatos_elige_lo_mismo() {
        let mut semilla = 12345u64;
        let mut azar = || {
            semilla ^= semilla << 13;
            semilla ^= semilla >> 7;
            semilla ^= semilla << 17;
            (semilla >> 40) as f32 / (1u64 << 24) as f32
        };
        // Picudas (un modelo seguro de sí), planas (todo el vocabulario cuenta) y con top-k.
        for caso in 0..60 {
            let n = 5000 + caso * 37;
            let escala = [30.0f32, 4.0, 0.05][caso % 3];
            let logits: alloc::vec::Vec<f32> = (0..n).map(|_| azar() * escala).collect();
            let (temp, top_p) = [(0.7f32, 0.9f32), (1.0, 0.95), (0.3, 0.5), (1.2, 1.0)][caso % 4];
            let mut a = Sampler::new(temp, top_p, 7 + caso as u64);
            let mut b = Sampler::new(temp, top_p, 7 + caso as u64);
            if caso % 5 == 0 {
                a.top_k = 40;
                b.top_k = 40;
            }
            for _ in 0..5 {
                assert_eq!(a.sample(&logits), muestra_ordenando_todo(&mut b, &logits), "caso {caso}");
            }
        }
    }
    use super::*;

    #[test]
    fn temp_cero_es_greedy() {
        let mut s = Sampler::greedy();
        assert_eq!(s.sample(&[0.1, 5.0, 0.3]), 1);
    }

    #[test]
    fn top_p_estrecho_elige_el_maximo() {
        // con top_p diminuto el núcleo es solo el token más probable
        let mut s = Sampler::new(1.0, 0.01, 42);
        for _ in 0..20 {
            assert_eq!(s.sample(&[0.0, 10.0, 0.0, 1.0]), 1);
        }
    }

    #[test]
    fn muestrea_solo_tokens_plausibles() {
        // dos tokens dominantes: nunca debe salir un token de logit ínfimo
        let mut s = Sampler::new(0.8, 0.9, 7);
        let mut vistos = std::collections::BTreeSet::new();
        let logits = [8.0, 8.0, -20.0, -20.0];
        for _ in 0..200 {
            let t = s.sample(&logits);
            assert!(t == 0 || t == 1, "token improbable {t}");
            vistos.insert(t);
        }
        // y con temperatura alta debe variar entre los dos
        assert_eq!(vistos.len(), 2);
    }

    #[test]
    fn determinista_con_misma_semilla() {
        let logits: Vec<f32> = (0..100).map(|i| (i % 13) as f32 * 0.3).collect();
        let mut a = Sampler::new(1.0, 0.95, 1234);
        let mut b = Sampler::new(1.0, 0.95, 1234);
        for _ in 0..50 {
            assert_eq!(a.sample(&logits), b.sample(&logits));
        }
    }
}
