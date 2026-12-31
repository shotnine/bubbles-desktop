//! The EVS voice codec FaceTime uses, from an `evs.wasm` the user supplies.
//!
//! EVS is patented and its reference code may not be redistributed, so the
//! app never ships it. The module runs in a WebAssembly sandbox because the
//! decoder is fed by whoever is on the other end of the call.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{bail, Context, Result};
use wasmtime::{Caller, Config, Engine, Instance, Linker, Memory, Module, Store, TypedFunc, Val};

/// Interface version of `evs.wasm` this code speaks.
const ABI: i32 = 2;
/// What we send: 24.4 kbit/s, super-wideband, 20 ms frames.
pub const SEND_RATE: usize = 32_000;
pub const SEND_FRAME: usize = SEND_RATE / 50;
const SEND_BITRATE: i32 = 24_400;
const SUPER_WIDEBAND: i32 = 2;
/// No call may run longer than this many ticks of [`TICK`].
const MAX_TICKS: u64 = 20;
const TICK: std::time::Duration = std::time::Duration::from_millis(50);

/// Payload sizes in bytes of the EVS primary modes, with their frame type.
const FRAME_SIZES: [(usize, i32); 13] = [
    (7, 0), (18, 1), (20, 2), (24, 3), (33, 4), (41, 5), (61, 6),
    (80, 7), (120, 8), (160, 9), (240, 10), (320, 11), (6, 12),
];

fn frame_type(len: usize) -> Option<i32> {
    FRAME_SIZES.iter().find(|(size, _)| *size == len).map(|(_, t)| *t)
}

/// Where the user's codec is kept once added.
pub fn codec_path() -> PathBuf {
    glib::user_data_dir().join("bubbles").join("codecs").join("evs.wasm")
}

/// The compiled codec. Compiling takes a moment, so it is kept.
#[derive(Clone)]
pub struct Evs {
    engine: Engine,
    module: Module,
}

impl Evs {
    /// The codec at `path`, compiled once per process.
    pub fn cached(path: &Path) -> Result<Self> {
        static CACHE: Mutex<Option<Evs>> = Mutex::new(None);
        let mut cache = CACHE.lock().unwrap();
        if let Some(evs) = &*cache {
            return Ok(evs.clone());
        }
        let evs = Self::load(path)?;
        *cache = Some(evs.clone());
        Ok(evs)
    }

    /// Compile and try out a codec file.
    pub fn load(path: &Path) -> Result<Self> {
        let bytes = std::fs::read(path).with_context(|| format!("cannot read {}", path.display()))?;
        let mut config = Config::new();
        config.epoch_interruption(true);
        let engine = Engine::new(&config).map_err(|e| anyhow::anyhow!("{e:#}"))?;
        let module = Module::from_binary(&engine, &bytes)
            .map_err(|e| anyhow::anyhow!("not a usable codec: {e:#}"))?;
        // Ticks let a stuck codec be interrupted instead of freezing a call.
        let weak = engine.weak();
        std::thread::Builder::new().name("evs-ticks".into()).spawn(move || {
            while let Some(engine) = weak.upgrade() {
                engine.increment_epoch();
                drop(engine);
                std::thread::sleep(TICK);
            }
        })?;
        let evs = Self { engine, module };
        evs.encoder()?;
        Ok(evs)
    }

    pub fn encoder(&self) -> Result<Encoder> {
        let mut vm = Vm::new(self)?;
        let handle = vm.call(
            "evs_encoder_create",
            &[SEND_RATE as i32, SEND_BITRATE, SUPER_WIDEBAND, 0, 0, 0],
        )?;
        if handle == 0 {
            bail!("the codec could not start an encoder");
        }
        let input = vm.call("evs_encoder_pcm_ptr", &[handle])? as usize;
        let output = vm.call("evs_encoder_output_ptr", &[handle])? as usize;
        if vm.call("evs_encoder_frame_samples", &[handle])? as usize != SEND_FRAME {
            bail!("the codec uses an unexpected frame size");
        }
        let encode = vm.func("evs_encoder_encode")?;
        let result = vm
            .instance
            .get_typed_func::<i32, i64>(&mut vm.store, "evs_encoder_result")
            .map_err(|e| anyhow::anyhow!("{e:#}"))?;
        Ok(Encoder { vm, handle, input, output, encode, result })
    }

    /// A decoder giving `rate` samples per second.
    pub fn decoder(&self, rate: usize) -> Result<Decoder> {
        let mut vm = Vm::new(self)?;
        let handle = vm.call("evs_decoder_create", &[rate as i32])?;
        if handle == 0 {
            bail!("the codec could not start a decoder");
        }
        let input = vm.call("evs_decoder_input_ptr", &[handle])? as usize;
        let capacity = vm.call("evs_decoder_input_capacity", &[handle])? as usize;
        let output = vm.call("evs_decoder_output_ptr", &[handle])? as usize;
        let decode = vm
            .instance
            .get_typed_func(&mut vm.store, "evs_decoder_decode")
            .map_err(|e| anyhow::anyhow!("{e:#}"))?;
        Ok(Decoder { vm, handle, input, capacity, output, samples: rate / 50, decode })
    }
}

/// One running copy of the module.
struct Vm {
    store: Store<()>,
    instance: Instance,
    memory: Memory,
}

impl Vm {
    fn new(evs: &Evs) -> Result<Self> {
        let mut store = Store::new(&evs.engine, ());
        store.set_epoch_deadline(MAX_TICKS);
        let mut linker = Linker::new(&evs.engine);
        // The C runtime asks for these; the codec needs no files or clock. It
        // is told there are no environment variables, every other call answers
        // "not supported", and an exit stops the codec.
        for import in evs.module.imports() {
            let wasmtime::ExternType::Func(ty) = import.ty() else {
                bail!("the codec wants something unexpected: {}", import.name());
            };
            let name = import.name().to_string();
            linker
                .func_new(import.module(), import.name(), ty, move |mut vm: Caller<'_, ()>, args, results| {
                    let mut answer = 52; // ENOSYS
                    match name.as_str() {
                        "proc_exit" => return Err(wasmtime::Error::msg("the codec stopped")),
                        "environ_get" => answer = 0,
                        "environ_sizes_get" => {
                            let memory = vm.get_export("memory").and_then(|m| m.into_memory());
                            for at in args.iter().filter_map(Val::i32) {
                                if let Some(m) = memory {
                                    m.write(&mut vm, at as u32 as usize, &[0; 4])?;
                                }
                            }
                            answer = 0;
                        }
                        _ => {}
                    }
                    for r in results {
                        *r = Val::I32(answer);
                    }
                    Ok(())
                })
                .map_err(|e| anyhow::anyhow!("{e:#}"))?;
        }
        let instance = linker
            .instantiate(&mut store, &evs.module)
            .map_err(|e| anyhow::anyhow!("{e:#}"))?;
        let memory = instance
            .get_memory(&mut store, "memory")
            .context("the codec exports no memory")?;
        let mut vm = Self { store, instance, memory };
        if let Ok(init) = vm.instance.get_typed_func::<(), ()>(&mut vm.store, "_initialize") {
            init.call(&mut vm.store, ()).map_err(|e| anyhow::anyhow!("{e:#}"))?;
        }
        let abi = vm.call("evs_abi_version", &[])?;
        if abi != ABI {
            bail!("this evs.wasm uses interface {abi}, but version {ABI} is needed");
        }
        Ok(vm)
    }

    fn func(&mut self, name: &str) -> Result<TypedFunc<i32, i32>> {
        self.instance
            .get_typed_func(&mut self.store, name)
            .map_err(|e| anyhow::anyhow!("{e:#}"))
    }

    fn call(&mut self, name: &str, args: &[i32]) -> Result<i32> {
        self.store.set_epoch_deadline(MAX_TICKS);
        let func = self
            .instance
            .get_func(&mut self.store, name)
            .with_context(|| format!("the codec has no {name}"))?;
        let args: Vec<Val> = args.iter().map(|a| Val::I32(*a)).collect();
        let mut out = [Val::I32(0)];
        func.call(&mut self.store, &args, &mut out)
            .map_err(|e| anyhow::anyhow!("{name}: {e:#}"))?;
        out[0].i32().context("unexpected codec result")
    }

    fn write(&mut self, at: usize, bytes: &[u8]) -> Result<()> {
        self.memory.write(&mut self.store, at, bytes).context("codec memory")
    }

    fn read(&self, at: usize, len: usize) -> Result<&[u8]> {
        self.memory.data(&self.store).get(at..at + len).context("codec memory")
    }

    fn read_samples(&self, at: usize, count: usize) -> Result<Vec<i16>> {
        Ok(self
            .read(at, count * 2)?
            .chunks_exact(2)
            .map(|b| i16::from_le_bytes([b[0], b[1]]))
            .collect())
    }
}

pub struct Encoder {
    vm: Vm,
    handle: i32,
    input: usize,
    output: usize,
    encode: TypedFunc<i32, i32>,
    result: TypedFunc<i32, i64>,
}

impl Encoder {
    /// Encode exactly [`SEND_FRAME`] samples (20 ms at [`SEND_RATE`]).
    pub fn encode(&mut self, samples: &[i16]) -> Result<Vec<u8>> {
        if samples.len() != SEND_FRAME {
            bail!("a frame needs {SEND_FRAME} samples, not {}", samples.len());
        }
        let bytes: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
        self.vm.write(self.input, &bytes)?;
        self.vm.store.set_epoch_deadline(MAX_TICKS);
        let rc = self.encode.call(&mut self.vm.store, self.handle).map_err(|e| anyhow::anyhow!("{e:#}"))?;
        if rc != 0 {
            bail!("the codec refused a frame ({rc})");
        }
        let packed = self.result.call(&mut self.vm.store, self.handle).map_err(|e| anyhow::anyhow!("{e:#}"))?;
        let len = (packed as u64 >> 32) as usize;
        Ok(self.vm.read(self.output, len)?.to_vec())
    }
}

pub struct Decoder {
    vm: Vm,
    handle: i32,
    input: usize,
    capacity: usize,
    output: usize,
    samples: usize,
    #[allow(clippy::type_complexity)]
    decode: TypedFunc<(i32, i32, i32, i32, i32, i32, i32), i32>,
}

impl Decoder {
    /// Decode one frame to 20 ms of sound. `None` stands for a lost frame:
    /// the codec fills the gap from what came before.
    pub fn decode(&mut self, frame: Option<&[u8]>) -> Result<Vec<i16>> {
        // Some senders put a one-byte table of contents before the frame.
        let known = frame.and_then(|f| {
            frame_type(f.len())
                .map(|t| (f, t))
                .or_else(|| f.get(1..).and_then(|r| frame_type(r.len()).map(|t| (r, t))))
        });
        let (bits, kind, good) = match known {
            Some((f, t)) if f.len() <= self.capacity => {
                self.vm.write(self.input, f)?;
                (f.len() as i32 * 8, t, 1)
            }
            _ => (0, 15, 0), // "no data"
        };
        self.vm.store.set_epoch_deadline(MAX_TICKS);
        let rc = self
            .decode
            .call(&mut self.vm.store, (self.handle, bits, 0, kind, good, 0, 0))
            .map_err(|e| anyhow::anyhow!("{e:#}"))?;
        if rc != 0 {
            bail!("the codec could not decode a frame ({rc})");
        }
        self.vm.read_samples(self.output, self.samples)
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    /// The codec can't be shipped, so these run only where one is installed.
    pub fn installed() -> Option<Evs> {
        let home = std::env::var_os("HOME").map(PathBuf::from)?;
        [codec_path(), home.join("linux-imessage/codecs/evs.wasm")]
            .iter()
            .find(|p| p.exists())
            .map(|p| Evs::cached(p).expect("installed codec loads"))
    }

    pub fn tone(count: usize, rate: usize, hz: f64) -> Vec<i16> {
        (0..count)
            .map(|i| (8000.0 * (std::f64::consts::TAU * hz * i as f64 / rate as f64).sin()) as i16)
            .collect()
    }

    pub fn rms(samples: &[i16]) -> f64 {
        (samples.iter().map(|&s| f64::from(s).powi(2)).sum::<f64>() / samples.len().max(1) as f64).sqrt()
    }

    #[test]
    fn a_tone_survives_encoding_loss_and_junk() {
        let Some(evs) = installed() else { return };
        let mut enc = evs.encoder().unwrap();
        let mut dec = evs.decoder(48_000).unwrap();
        let mut heard = Vec::new();
        for (i, frame) in tone(SEND_FRAME * 60, SEND_RATE, 440.0).chunks(SEND_FRAME).enumerate() {
            let coded = enc.encode(frame).unwrap();
            assert_eq!(coded.len(), 61);
            let sound = match i {
                30 => dec.decode(None),
                31 => dec.decode(Some(&[0xff; 5])), // no such size: treated as lost
                32 => dec.decode(Some(&[&[0x06], &coded[..]].concat())),
                _ => dec.decode(Some(&coded)),
            }
            .unwrap();
            assert_eq!(sound.len(), 960);
            heard.push(sound);
        }
        let level = rms(&heard[40..].concat());
        assert!((4500.0..6500.0).contains(&level), "tone level {level}");
        assert!(rms(&heard[30]) > 1000.0, "a lost frame is filled in, not silent");
    }

    #[test]
    fn random_frames_never_break_the_decoder() {
        let Some(evs) = installed() else { return };
        let mut dec = evs.decoder(48_000).unwrap();
        for i in 0..200usize {
            let (size, _) = FRAME_SIZES[i % 9];
            let junk: Vec<u8> = (0..size).map(|_| rand::random()).collect();
            if dec.decode(Some(&junk)).is_err() {
                dec = evs.decoder(48_000).unwrap(); // what a call does too
            }
        }
    }

    #[test]
    fn a_file_that_is_not_the_codec_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("evs.wasm");
        std::fs::write(&path, b"not wasm").unwrap();
        assert!(Evs::load(&path).is_err());
        // A valid but empty module has none of the codec's functions.
        std::fs::write(&path, b"\0asm\x01\0\0\0").unwrap();
        assert!(Evs::load(&path).is_err());
    }
}
