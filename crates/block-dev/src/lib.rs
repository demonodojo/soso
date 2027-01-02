//! Abstracción de dispositivo de bloques compartida entre el kernel
//! (virtio-blk) y las herramientas de host (fichero imagen, memoria).

#![cfg_attr(not(feature = "std"), no_std)]

extern crate alloc;

pub const BLOCK_SIZE: usize = 4096;
pub type Block = [u8; BLOCK_SIZE];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockError {
    Io,
    OutOfRange,
}

pub trait BlockDevice {
    fn block_count(&self) -> u64;
    fn read_block(&mut self, block: u64, buf: &mut Block) -> Result<(), BlockError>;
    fn write_block(&mut self, block: u64, buf: &Block) -> Result<(), BlockError>;
    fn flush(&mut self) -> Result<(), BlockError>;

    /// Write a batch of distinct logical blocks. The default backend
    /// provides no atomicity beyond its existing write/flush contract.
    /// Authenticated CoW devices may publish the whole batch atomically.
    /// Callers must still flush before publishing any higher-level root.
    fn write_block_batch(&mut self, writes: &[(u64, &Block)]) -> Result<(), BlockError> {
        if writes.iter().any(|(n, _)| *n >= self.block_count()) {
            return Err(BlockError::OutOfRange);
        }
        for &(n, bytes) in writes {
            self.write_block(n, bytes)?;
        }
        Ok(())
    }

    /// Optional exact, address-only admission for a streamed sequence.
    /// True means the device has planned all batches under its exclusive
    /// lease and will enforce their order through finish_write_sequence.
    /// False means unsupported (raw and legacy devices retain their
    /// ordinary write/flush semantics). Never infer a reservation from false.
    /// No payload bytes need to be retained or read by the caller.
    /// The device may select the whole sequence only when it is finished:
    /// until then its writes are seen through this handle alone, and an
    /// unfinished sequence may leave no trace.
    fn begin_write_sequence(&mut self, batches:&[&[u64]]) -> Result<bool,BlockError>{
        if batches.iter().flat_map(|batch|batch.iter()).any(|&n|n>=self.block_count()){
            return Err(BlockError::OutOfRange);
        }
        Ok(false)
    }

    /// Check that all admitted writes completed, before publishing any
    /// higher-level root. Ordinary devices have no reservation to close.
    fn finish_write_sequence(&mut self)->Result<(),BlockError>{Ok(())}

    /// `true` si la **última** `read_block` se sirvió de una caché en RAM en
    /// vez de ir al dispositivo.
    ///
    /// Existe para que quien verifica integridad pueda no repetir el trabajo:
    /// un bloque que ya se comprobó al llegar del disco no se corrompe por
    /// leerlo otra vez de RAM. Medido en
    /// [N-012](../../../docs/self-improvement/native/N-012.md): un `stat`
    /// profundo equivalía a ~49 CRC de bloque de 4 KiB, casi todos repetidos.
    ///
    /// **Por defecto `false`**, que es lo seguro: quien no lo implemente se
    /// comporta como si cada lectura viniera del disco y se comprueba siempre.
    fn last_read_cached(&self) -> bool {
        false
    }

    /// Saca `block` de la caché, si la hay.
    ///
    /// Lo llama quien detecta que un bloque está corrupto: sin esto, el bloque
    /// malo se quedaría cacheado y la **siguiente** lectura sería un acierto,
    /// que con `last_read_cached` se daría por bueno sin comprobarlo. Un
    /// error que se detecta una vez y después se calla es peor que no
    /// detectarlo.
    fn invalidate_block(&mut self, block: u64) {
        let _ = block;
    }

    /// Vacía la caché de lectura, si la hay.
    ///
    /// Quien va a fiarse de lo que hay en el dispositivo (y no de una copia
    /// anterior en RAM) lo llama antes de releer. Sin caché no hace nada.
    fn invalidate_all(&mut self) {}

    /// Cuántos bloques admite el dispositivo en **una sola** petición. 1 = no
    /// sabe agrupar, y el llamante no debe molestarse en juntar rangos.
    ///
    /// Existe porque el tope no es del formato sino del transporte: virtio
    /// rebota por un buffer DMA físicamente contiguo y NVMe por una lista PRP,
    /// y cada uno se rinde a un tamaño distinto.
    fn max_blocks_per_request(&self) -> usize {
        1
    }

    /// Lee `buf.len() / BLOCK_SIZE` bloques consecutivos desde `start`.
    ///
    /// El método por defecto es el bucle de toda la vida, para que los
    /// dispositivos de host (imagen en fichero, memoria) sigan funcionando sin
    /// tocarlos. Los backends que sepan servirlo en una petición lo
    /// sobrescriben — y ahí está toda la ganancia: hasta ahora **cada bloque de
    /// 4 KiB costaba un viaje completo al dispositivo** (medido: 178 us, o sea
    /// 22 MB/s, en un disco que no existe).
    fn read_blocks(&mut self, start: u64, buf: &mut [u8]) -> Result<(), BlockError> {
        if buf.len() % BLOCK_SIZE != 0 {
            return Err(BlockError::OutOfRange);
        }
        for (i, trozo) in buf.chunks_exact_mut(BLOCK_SIZE).enumerate() {
            let b: &mut Block = trozo.try_into().map_err(|_| BlockError::OutOfRange)?;
            self.read_block(start + i as u64, b)?;
        }
        Ok(())
    }
}

/// Dispositivo en memoria: tests y construcción de imágenes pequeñas.
#[derive(Clone)]
pub struct MemBlockDevice {
    data: alloc::vec::Vec<u8>,
    #[cfg(feature = "std")]
    reads: std::cell::Cell<u64>,
}

impl MemBlockDevice {
    pub fn new(blocks: u64) -> Self {
        Self {
            data: alloc::vec![0; blocks as usize * BLOCK_SIZE],
            #[cfg(feature = "std")]
            reads: std::cell::Cell::new(0),
        }
    }

    #[cfg(feature = "std")]
    pub fn read_count(&self) -> u64 {
        self.reads.get()
    }

    pub fn data(&self) -> &[u8] {
        &self.data
    }

    pub fn data_mut(&mut self) -> &mut [u8] {
        &mut self.data
    }

    /// Amplía la imagen en memoria (tests de grow).
    pub fn grow_to_blocks(&mut self, blocks: u64) {
        self.data.resize(blocks as usize * BLOCK_SIZE, 0);
    }
}

impl BlockDevice for MemBlockDevice {
    fn block_count(&self) -> u64 {
        (self.data.len() / BLOCK_SIZE) as u64
    }

    fn read_block(&mut self, block: u64, buf: &mut Block) -> Result<(), BlockError> {
        #[cfg(feature = "std")]
        self.reads.set(self.reads.get() + 1);
        let off = block as usize * BLOCK_SIZE;
        let src = self.data.get(off..off + BLOCK_SIZE).ok_or(BlockError::OutOfRange)?;
        buf.copy_from_slice(src);
        Ok(())
    }

    fn write_block(&mut self, block: u64, buf: &Block) -> Result<(), BlockError> {
        let off = block as usize * BLOCK_SIZE;
        let dst = self.data.get_mut(off..off + BLOCK_SIZE).ok_or(BlockError::OutOfRange)?;
        dst.copy_from_slice(buf);
        Ok(())
    }

    fn flush(&mut self) -> Result<(), BlockError> {
        Ok(())
    }

    fn max_blocks_per_request(&self) -> usize {
        usize::MAX
    }

    /// Una petición, una copia. Es lo que hace que `read_count()` cuente
    /// **peticiones** y no bloques, y por tanto lo que permite a los tests de
    /// host afirmar que la agrupación ocurre de verdad.
    fn read_blocks(&mut self, start: u64, buf: &mut [u8]) -> Result<(), BlockError> {
        if buf.len() % BLOCK_SIZE != 0 {
            return Err(BlockError::OutOfRange);
        }
        #[cfg(feature = "std")]
        self.reads.set(self.reads.get() + 1);
        let off = start as usize * BLOCK_SIZE;
        let src = self
            .data
            .get(off..off + buf.len())
            .ok_or(BlockError::OutOfRange)?;
        buf.copy_from_slice(src);
        Ok(())
    }
}

#[cfg(feature = "std")]
mod sparse_dev {
    use super::*;
    use std::collections::HashMap;

    /// Dispositivo sparse: `block_count` grande sin reservar toda la RAM.
    pub struct SparseBlockDevice {
        blocks: u64,
        data: HashMap<u64, Block>,
    }

    impl SparseBlockDevice {
        pub fn new(blocks: u64) -> Self {
            Self {
                blocks,
                data: HashMap::new(),
            }
        }
    }

    impl BlockDevice for SparseBlockDevice {
        fn block_count(&self) -> u64 {
            self.blocks
        }

        fn read_block(&mut self, block: u64, buf: &mut Block) -> Result<(), BlockError> {
            if block >= self.blocks {
                return Err(BlockError::OutOfRange);
            }
            if let Some(b) = self.data.get(&block) {
                buf.copy_from_slice(b);
            } else {
                buf.fill(0);
            }
            Ok(())
        }

        fn write_block(&mut self, block: u64, buf: &Block) -> Result<(), BlockError> {
            if block >= self.blocks {
                return Err(BlockError::OutOfRange);
            }
            self.data.insert(block, *buf);
            Ok(())
        }

        fn flush(&mut self) -> Result<(), BlockError> {
            Ok(())
        }
    }
}

#[cfg(feature = "std")]
pub use sparse_dev::SparseBlockDevice;

#[cfg(feature = "std")]
mod file_dev {
    use super::*;
    use std::fs::{File, OpenOptions};
    use std::io::{Read, Seek, SeekFrom, Write};
    use std::path::Path;

    /// Imagen de disco en un fichero del host (mkfs, tests de integración).
    pub struct FileBlockDevice {
        file: File,
        blocks: u64,
    }

    impl FileBlockDevice {
        pub fn create(path: &Path, blocks: u64) -> std::io::Result<Self> {
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(true)
                .open(path)?;
            file.set_len(blocks * BLOCK_SIZE as u64)?;
            Ok(Self { file, blocks })
        }

        /// Check an opened regular image before truncating the same handle.
        /// Use for format-aware mkfs tools; the check must not mutate the file.
        pub fn create_checked(
            path: &Path, blocks: u64,
            check: impl FnOnce(&mut File) -> std::io::Result<()>,
        ) -> std::io::Result<Self> {
            let mut file = OpenOptions::new().read(true).write(true).create(true)
                .truncate(false).open(path)?;
            if !file.metadata()?.is_file() {
                return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "not a regular image file"));
            }
            file.try_lock().map_err(|e| std::io::Error::other(format!("image lock: {e:?}")))?;
            check(&mut file)?;
            let bytes = blocks.checked_mul(BLOCK_SIZE as u64)
                .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "image too large"))?;
            file.set_len(0)?;
            file.set_len(bytes)?;
            Ok(Self { file, blocks })
        }

        pub fn open(path: &Path) -> std::io::Result<Self> {
            let file = OpenOptions::new().read(true).write(true).open(path)?;
            let blocks = file.metadata()?.len() / BLOCK_SIZE as u64;
            Ok(Self { file, blocks })
        }
    }

    impl BlockDevice for FileBlockDevice {
        fn block_count(&self) -> u64 {
            self.blocks
        }

        fn read_block(&mut self, block: u64, buf: &mut Block) -> Result<(), BlockError> {
            if block >= self.blocks {
                return Err(BlockError::OutOfRange);
            }
            self.file
                .seek(SeekFrom::Start(block * BLOCK_SIZE as u64))
                .and_then(|_| self.file.read_exact(buf))
                .map_err(|_| BlockError::Io)
        }

        fn write_block(&mut self, block: u64, buf: &Block) -> Result<(), BlockError> {
            if block >= self.blocks {
                return Err(BlockError::OutOfRange);
            }
            self.file
                .seek(SeekFrom::Start(block * BLOCK_SIZE as u64))
                .and_then(|_| self.file.write_all(buf))
                .map_err(|_| BlockError::Io)
        }

        fn flush(&mut self) -> Result<(), BlockError> {
            self.file.sync_all().map_err(|_| BlockError::Io)
        }
    }
}

#[cfg(feature = "std")]
pub use file_dev::FileBlockDevice;
