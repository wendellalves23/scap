use std::{
    mem::size_of,
    sync::{
        atomic::{AtomicBool, AtomicU8},
        mpsc::{self, sync_channel, SyncSender},
    },
    thread::JoinHandle,
    time::{Duration, SystemTime},
};

use pipewire as pw;
use pw::{
    context::ContextRc,
    main_loop::MainLoopRc,
    properties::properties,
    spa::{
        self,
        param::{
            format::{FormatProperties, MediaSubtype, MediaType},
            video::VideoFormat,
            ParamType,
        },
        pod::{Pod, Property},
        sys::{
            spa_buffer, spa_meta_header, SPA_META_Header, SPA_PARAM_META_size, SPA_PARAM_META_type,
        },
        utils::{Direction, SpaTypes},
    },
    stream::{Stream, StreamRc, StreamState},
};

use crate::{
    capturer::Options,
    frame::{BGRAFrame, BGRxFrame, Frame, RGBFrame, RGBxFrame, VideoFrame, XBGRFrame},
};

use self::{error::LinCapError, portal::ScreenCastPortal};

mod error;
mod portal;

static CAPTURER_STATE: AtomicU8 = AtomicU8::new(0);
static STREAM_STATE_CHANGED_TO_ERROR: AtomicBool = AtomicBool::new(false);

#[derive(Clone)]
struct ListenerUserData {
    pub tx: mpsc::Sender<Frame>,
    pub format: spa::param::video::VideoInfoRaw,
    /// Wall-clock instant paired with the first presentation timestamp, so
    /// monotonic PipeWire timestamps can be reported as `SystemTime`s.
    pub pts_anchor: Option<(i64, SystemTime)>,
}

impl ListenerUserData {
    fn display_time(&mut self, pts: i64) -> SystemTime {
        let (base_pts, base_time) = *self
            .pts_anchor
            .get_or_insert_with(|| (pts, SystemTime::now()));
        let elapsed = pts.saturating_sub(base_pts).max(0);
        base_time
            .checked_add(Duration::from_nanos(elapsed as u64))
            .unwrap_or(base_time)
    }
}

fn rgba_to_bgra(mut data: Vec<u8>) -> Vec<u8> {
    for pixel in data.chunks_exact_mut(4) {
        pixel.swap(0, 2);
    }
    data
}

fn param_changed_callback(
    _stream: &Stream,
    user_data: &mut ListenerUserData,
    id: u32,
    param: Option<&Pod>,
) {
    let Some(param) = param else {
        return;
    };
    if id != pw::spa::param::ParamType::Format.as_raw() {
        return;
    }
    let (media_type, media_subtype) = match pw::spa::param::format_utils::parse_format(param) {
        Ok(v) => v,
        Err(_) => return,
    };

    if media_type != MediaType::Video || media_subtype != MediaSubtype::Raw {
        return;
    }

    if let Err(e) = user_data.format.parse(param) {
        eprintln!("pipewire: Failed to parse format parameter: {e}");
        STREAM_STATE_CHANGED_TO_ERROR.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

fn state_changed_callback(
    _stream: &Stream,
    _user_data: &mut ListenerUserData,
    _old: StreamState,
    new: StreamState,
) {
    if let StreamState::Error(e) = new {
        eprintln!("pipewire: State changed to error({e})");
        STREAM_STATE_CHANGED_TO_ERROR.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

unsafe fn get_timestamp(buffer: *mut spa_buffer) -> i64 {
    let n_metas = (*buffer).n_metas;
    if n_metas > 0 && !(*buffer).metas.is_null() {
        let mut meta_ptr = (*buffer).metas;
        let metas_end = (*buffer).metas.wrapping_add(n_metas as usize);
        while meta_ptr != metas_end {
            if (*meta_ptr).type_ == SPA_META_Header && !(*meta_ptr).data.is_null() {
                let meta_header: &mut spa_meta_header =
                    &mut *((*meta_ptr).data as *mut spa_meta_header);
                return meta_header.pts;
            }
            meta_ptr = meta_ptr.wrapping_add(1);
        }
        0
    } else {
        0
    }
}

fn process_callback(stream: &Stream, user_data: &mut ListenerUserData) {
    let buffer = unsafe { stream.dequeue_raw_buffer() };
    if !buffer.is_null() {
        'outside: {
            let buffer = unsafe { (*buffer).buffer };
            if buffer.is_null() {
                break 'outside;
            }
            let timestamp = unsafe { get_timestamp(buffer) };
            let display_time = user_data.display_time(timestamp);

            let n_datas = unsafe { (*buffer).n_datas };
            if n_datas < 1 || unsafe { (*buffer).datas.is_null() } {
                break 'outside;
            }
            let frame_size = user_data.format.size();
            let frame_data: Vec<u8> = unsafe {
                std::slice::from_raw_parts(
                    (*(*buffer).datas).data as *mut u8,
                    (*(*buffer).datas).maxsize as usize,
                )
                .to_vec()
            };

            let width = frame_size.width as i32;
            let height = frame_size.height as i32;
            let frame = match user_data.format.format() {
                VideoFormat::RGBx => Some(Frame::Video(VideoFrame::RGBx(RGBxFrame {
                    display_time,
                    width,
                    height,
                    data: frame_data,
                }))),
                VideoFormat::RGB => Some(Frame::Video(VideoFrame::RGB(RGBFrame {
                    display_time,
                    width,
                    height,
                    data: frame_data,
                }))),
                VideoFormat::xBGR => Some(Frame::Video(VideoFrame::XBGR(XBGRFrame {
                    display_time,
                    width,
                    height,
                    data: frame_data,
                }))),
                VideoFormat::BGRx => Some(Frame::Video(VideoFrame::BGRx(BGRxFrame {
                    display_time,
                    width,
                    height,
                    data: frame_data,
                }))),
                VideoFormat::RGBA => Some(Frame::Video(VideoFrame::BGRA(BGRAFrame {
                    display_time,
                    width,
                    height,
                    data: rgba_to_bgra(frame_data),
                }))),
                format => {
                    eprintln!("pipewire: unsupported frame format {format:?}");
                    STREAM_STATE_CHANGED_TO_ERROR.store(true, std::sync::atomic::Ordering::Relaxed);
                    None
                }
            };

            if let Some(frame) = frame {
                if user_data.tx.send(frame).is_err() {
                    STREAM_STATE_CHANGED_TO_ERROR.store(true, std::sync::atomic::Ordering::Relaxed);
                }
            }
        }
    } else {
        eprintln!("Out of buffers");
    }

    unsafe { stream.queue_raw_buffer(buffer) };
}

// TODO: Format negotiation
fn pipewire_capturer(
    options: Options,
    tx: mpsc::Sender<Frame>,
    ready_sender: &SyncSender<Result<(), String>>,
    stream_id: u32,
) -> Result<(), LinCapError> {
    pw::init();

    let mainloop = MainLoopRc::new(None)?;
    let context = ContextRc::new(&mainloop, None)?;
    let core = context.connect_rc(None)?;

    let user_data = ListenerUserData {
        tx,
        format: Default::default(),
        pts_anchor: None,
    };

    let stream = StreamRc::new(
        core,
        "scap",
        properties! {
            *pw::keys::MEDIA_TYPE => "Video",
            *pw::keys::MEDIA_CATEGORY => "Capture",
            *pw::keys::MEDIA_ROLE => "Screen",
        },
    )?;

    let _listener = stream
        .add_local_listener_with_user_data(user_data.clone())
        .state_changed(state_changed_callback)
        .param_changed(param_changed_callback)
        .process(process_callback)
        .register()?;

    let obj = pw::spa::pod::object!(
        pw::spa::utils::SpaTypes::ObjectParamFormat,
        pw::spa::param::ParamType::EnumFormat,
        pw::spa::pod::property!(FormatProperties::MediaType, Id, MediaType::Video),
        pw::spa::pod::property!(FormatProperties::MediaSubtype, Id, MediaSubtype::Raw),
        pw::spa::pod::property!(
            FormatProperties::VideoFormat,
            Choice,
            Enum,
            Id,
            pw::spa::param::video::VideoFormat::RGB,
            pw::spa::param::video::VideoFormat::RGBA,
            pw::spa::param::video::VideoFormat::RGBx,
            pw::spa::param::video::VideoFormat::BGRx,
        ),
        pw::spa::pod::property!(
            FormatProperties::VideoSize,
            Choice,
            Range,
            Rectangle,
            pw::spa::utils::Rectangle {
                // Default
                width: 128,
                height: 128,
            },
            pw::spa::utils::Rectangle {
                // Min
                width: 1,
                height: 1,
            },
            pw::spa::utils::Rectangle {
                // Max
                width: 4096,
                height: 4096,
            }
        ),
        pw::spa::pod::property!(
            FormatProperties::VideoMaxFramerate,
            Fraction,
            pw::spa::utils::Fraction {
                num: options.fps,
                denom: 1
            }
        ),
    );

    let metas_obj = pw::spa::pod::object!(
        SpaTypes::ObjectParamMeta,
        ParamType::Meta,
        Property::new(
            SPA_PARAM_META_type,
            pw::spa::pod::Value::Id(pw::spa::utils::Id(SPA_META_Header))
        ),
        Property::new(
            SPA_PARAM_META_size,
            pw::spa::pod::Value::Int(size_of::<pw::spa::sys::spa_meta_header>() as i32)
        ),
    );

    let values: Vec<u8> = pw::spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &pw::spa::pod::Value::Object(obj),
    )?
    .0
    .into_inner();
    let metas_values: Vec<u8> = pw::spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &pw::spa::pod::Value::Object(metas_obj),
    )?
    .0
    .into_inner();

    let format_pod = pw::spa::pod::Pod::from_bytes(&values)
        .ok_or_else(|| LinCapError::new(String::from("Failed to read format pod")))?;
    let metas_pod = pw::spa::pod::Pod::from_bytes(&metas_values)
        .ok_or_else(|| LinCapError::new(String::from("Failed to read meta pod")))?;
    let mut params = [format_pod, metas_pod];

    stream.connect(
        Direction::Input,
        Some(stream_id),
        pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
        &mut params,
    )?;

    ready_sender.send(Ok(()))?;

    while CAPTURER_STATE.load(std::sync::atomic::Ordering::Relaxed) == 0 {
        std::thread::sleep(Duration::from_millis(10));
    }

    let pw_loop = mainloop.loop_();

    // User has called Capturer::start() and we start the main loop
    while CAPTURER_STATE.load(std::sync::atomic::Ordering::Relaxed) == 1
        && /* If the stream state got changed to `Error`, we exit. TODO: tell user that we exited */
          !STREAM_STATE_CHANGED_TO_ERROR.load(std::sync::atomic::Ordering::Relaxed)
    {
        pw_loop.iterate(pw::loop_::Timeout::Finite(Duration::from_millis(100)));
    }

    Ok(())
}

pub struct LinuxCapturer {
    capturer_join_handle: Option<JoinHandle<Result<(), LinCapError>>>,
    // The pipewire stream is deleted when the connection is dropped.
    // That's why we keep it alive
    _connection: dbus::blocking::Connection,
}

impl LinuxCapturer {
    pub fn new(options: &Options, tx: mpsc::Sender<Frame>) -> Result<Self, LinCapError> {
        let connection = dbus::blocking::Connection::new_session()?;
        let stream_id = ScreenCastPortal::new(&connection)
            .show_cursor(options.show_cursor)?
            .create_stream()?
            .pw_node_id();

        // TODO: Fix this hack
        let options = options.clone();
        let (ready_sender, ready_recv) = sync_channel(1);
        let capturer_join_handle = std::thread::spawn(move || {
            let res = pipewire_capturer(options, tx, &ready_sender, stream_id);
            if let Err(e) = &res {
                // If setup already reported success, the receiver is gone or
                // has the success message. Either way this is a no-op.
                let _ = ready_sender.try_send(Err(e.to_string()));
            }
            res
        });

        match ready_recv.recv() {
            Ok(Ok(())) => {}
            Ok(Err(message)) => {
                let _ = capturer_join_handle.join();
                return Err(LinCapError::new(message));
            }
            Err(_) => {
                let _ = capturer_join_handle.join();
                return Err(LinCapError::new(String::from(
                    "Capture thread stopped before setup completed",
                )));
            }
        }

        Ok(Self {
            capturer_join_handle: Some(capturer_join_handle),
            _connection: connection,
        })
    }

    pub fn start_capture(&self) {
        CAPTURER_STATE.store(1, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn stop_capture(&mut self) {
        CAPTURER_STATE.store(2, std::sync::atomic::Ordering::Relaxed);
        if let Some(handle) = self.capturer_join_handle.take() {
            match handle.join() {
                Ok(Ok(())) => {}
                Ok(Err(e)) => eprintln!("Error occurred capturing: {e}"),
                Err(_) => eprintln!("Capture thread panicked"),
            }
        }
        CAPTURER_STATE.store(0, std::sync::atomic::Ordering::Relaxed);
        STREAM_STATE_CHANGED_TO_ERROR.store(false, std::sync::atomic::Ordering::Relaxed);
    }
}

impl Drop for LinuxCapturer {
    fn drop(&mut self) {
        self.stop_capture();
    }
}

pub fn create_capturer(
    options: &Options,
    tx: mpsc::Sender<Frame>,
) -> Result<LinuxCapturer, LinCapError> {
    LinuxCapturer::new(options, tx)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_time_follows_presentation_timestamps() {
        let (tx, _rx) = mpsc::channel();
        let mut user_data = ListenerUserData {
            tx,
            format: Default::default(),
            pts_anchor: None,
        };

        let first = user_data.display_time(1_000);
        let after_two_seconds = user_data.display_time(1_000 + 2_000_000_000);

        assert_eq!(
            after_two_seconds.duration_since(first).unwrap(),
            Duration::from_secs(2)
        );
        // A timestamp older than the anchor cannot move the clock backwards.
        assert_eq!(user_data.display_time(0), first);
    }

    #[test]
    fn rgba_pixels_convert_to_bgra() {
        assert_eq!(
            rgba_to_bgra(vec![1, 2, 3, 4, 5, 6, 7, 8]),
            vec![3, 2, 1, 4, 7, 6, 5, 8]
        );
    }
}
