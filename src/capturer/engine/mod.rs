use std::{error::Error, fmt, sync::mpsc};

use super::Options;
use crate::frame::Frame;

#[cfg(target_os = "macos")]
pub mod mac;

#[cfg(target_os = "windows")]
mod win;

#[cfg(target_os = "linux")]
mod linux;

#[cfg(target_os = "macos")]
pub type ChannelItem = (
    cidre::arc::R<cidre::cm::SampleBuf>,
    cidre::sc::stream::OutputType,
);
#[cfg(not(target_os = "macos"))]
pub type ChannelItem = Frame;

#[derive(Debug)]
pub(crate) struct EngineError {
    message: String,
}

impl EngineError {
    pub(crate) fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for EngineError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl Error for EngineError {}

pub fn get_output_frame_size(options: &Options) -> [u32; 2] {
    #[cfg(target_os = "linux")]
    let _ = options;

    #[cfg(target_os = "macos")]
    {
        mac::get_output_frame_size(options)
    }

    #[cfg(target_os = "windows")]
    {
        win::get_output_frame_size(options)
    }

    #[cfg(target_os = "linux")]
    {
        // TODO: How to calculate this on Linux?
        [0, 0]
    }
}

pub struct Engine {
    options: Options,
    inner: Result<EngineInner, EngineError>,
}

struct EngineInner {
    #[cfg(target_os = "macos")]
    mac: (
        cidre::arc::R<mac::Capturer>,
        cidre::arc::R<mac::ErrorHandler>,
        cidre::arc::R<cidre::sc::Stream>,
    ),
    #[cfg(target_os = "macos")]
    error_flag: std::sync::Arc<std::sync::atomic::AtomicBool>,

    #[cfg(target_os = "windows")]
    win: win::WCStream,

    #[cfg(target_os = "linux")]
    linux: linux::LinuxCapturer,
}

impl EngineInner {
    fn new(options: &Options, tx: mpsc::Sender<ChannelItem>) -> Result<Self, EngineError> {
        #[cfg(target_os = "macos")]
        {
            let error_flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let mac = mac::create_capturer(options, tx, error_flag.clone())
                .map_err(|e| EngineError::new(e.to_string()))?;

            Ok(Self { mac, error_flag })
        }

        #[cfg(target_os = "windows")]
        {
            let win =
                win::create_capturer(options, tx).map_err(|e| EngineError::new(e.to_string()))?;
            Ok(Self { win })
        }

        #[cfg(target_os = "linux")]
        {
            let linux =
                linux::create_capturer(options, tx).map_err(|e| EngineError::new(e.to_string()))?;
            Ok(Self { linux })
        }
    }
}

impl Engine {
    /// Build an engine. This low-level constructor is kept for callers that
    /// already use it; [Capturer](crate::capturer::Capturer) uses
    /// [`Engine::try_new`] so it can report setup failures.
    pub fn new(options: &Options, tx: mpsc::Sender<ChannelItem>) -> Engine {
        Engine {
            options: options.clone(),
            inner: EngineInner::new(options, tx),
        }
    }

    pub(crate) fn try_new(
        options: &Options,
        tx: mpsc::Sender<ChannelItem>,
    ) -> Result<Engine, EngineError> {
        Ok(Engine {
            options: options.clone(),
            inner: Ok(EngineInner::new(options, tx)?),
        })
    }

    pub fn start(&mut self) {
        let Ok(inner) = &mut self.inner else {
            return;
        };

        #[cfg(target_os = "macos")]
        {
            use futures::executor::block_on;

            if let Err(e) = block_on(inner.mac.2.start()) {
                eprintln!("Failed to start capture: {e:?}");
            }
        }

        #[cfg(target_os = "windows")]
        {
            if let Err(e) = inner.win.start_capture() {
                eprintln!("Failed to start capture: {e}");
            }
        }

        #[cfg(target_os = "linux")]
        {
            inner.linux.start_capture();
        }
    }

    pub fn stop(&mut self) {
        let Ok(inner) = &mut self.inner else {
            return;
        };

        #[cfg(target_os = "macos")]
        {
            use futures::executor::block_on;

            if let Err(e) = block_on(inner.mac.2.stop()) {
                eprintln!("Failed to stop capture: {e:?}");
            }
        }

        #[cfg(target_os = "windows")]
        {
            inner.win.stop_capture();
        }

        #[cfg(target_os = "linux")]
        {
            inner.linux.stop_capture();
        }
    }

    pub fn get_output_frame_size(&mut self) -> [u32; 2] {
        get_output_frame_size(&self.options)
    }

    pub fn process_channel_item(&self, data: ChannelItem) -> Option<Frame> {
        let Ok(inner) = &self.inner else {
            return None;
        };

        #[cfg(target_os = "macos")]
        {
            mac::process_sample_buffer(data.0, data.1, self.options.output_type)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = inner;
            Some(data)
        }
    }
}
