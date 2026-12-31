#[cfg(target_os = "linux")]
pub mod alsa_duplex;
#[cfg(target_os = "windows")]
pub mod win_asio;
pub mod audio;
pub mod midi;
pub mod test_guitar;

pub use audio::{AudioDeviceInfo, AudioDevices, AudioEngine, AudioEngineHandle, AudioStreamConfig};
pub use midi::{MidiEventMsg, MidiManager, MidiPortInfo};
pub use test_guitar::{save_di_wav, save_exact_wav, CustomWavClip, TestGuitarStyle, TestGuitarSynth};
