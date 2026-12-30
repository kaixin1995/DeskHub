//! Demand-driven Windows WASAPI System Loopback Audio Capture -> KRP `OP_AUDIO_FRAME` (0x13)
//! 24 kHz Stereo 20 ms IMA-ADPCM encoder (exact wire match with DeskHub's `remoteAudioPlayer.ts`).
//!
//! Consumes 0% CPU when no remote DeskHub session is pulling audio; auto-stops 4s after last poll.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use kuku_proto::OP_AUDIO_FRAME;
use parking_lot::Mutex;

const TARGET_SAMPLE_RATE: u32 = 24_000;
const SAMPLES_PER_FRAME: usize = 480; // 20ms @ 24kHz
const CODEC_IMA_ADPCM_STEREO: u8 = 1;
const RING_CAPACITY: usize = 16;

const IMA_INDEX_TABLE: [i8; 16] = [
    -1, -1, -1, -1, 2, 4, 6, 8, -1, -1, -1, -1, 2, 4, 6, 8,
];

const IMA_STEP_TABLE: [i32; 89] = [
    7, 8, 9, 10, 11, 12, 13, 14, 16, 17, 19, 21, 23, 25, 28, 31, 34, 37, 41, 45, 50, 55, 60, 66,
    73, 80, 88, 97, 107, 118, 130, 143, 157, 173, 190, 209, 230, 253, 279, 307, 337, 371, 408, 449,
    494, 544, 598, 658, 724, 796, 876, 963, 1060, 1166, 1282, 1411, 1552, 1707, 1878, 2066, 2272,
    2499, 2749, 3024, 3327, 3660, 4026, 4428, 4871, 5358, 5894, 6484, 7132, 7845, 8630, 9493,
    10442, 11487, 12635, 13899, 15289, 16818, 18500, 20350, 22385, 24623, 27086, 29794, 32767,
];

#[derive(Default)]
pub struct ImaAdpcmState {
    pred_l: i32,
    idx_l: i32,
    pred_r: i32,
    idx_r: i32,
}

#[inline]
fn encode_ima_nibble(sample: i16, pred: &mut i32, idx: &mut i32) -> u8 {
    let step = IMA_STEP_TABLE[*idx as usize];
    let mut diff = i32::from(sample) - *pred;
    let mut nibble = 0u8;
    if diff < 0 {
        nibble = 8;
        diff = -diff;
    }
    let mut vpdiff = step >> 3;
    if diff >= step {
        nibble |= 4;
        diff -= step;
        vpdiff += step;
    }
    let step2 = step >> 1;
    if diff >= step2 {
        nibble |= 2;
        diff -= step2;
        vpdiff += step2;
    }
    let step4 = step >> 2;
    if diff >= step4 {
        nibble |= 1;
        vpdiff += step4;
    }
    if (nibble & 8) != 0 {
        *pred -= vpdiff;
    } else {
        *pred += vpdiff;
    }
    *pred = (*pred).clamp(-32768, 32767);
    *idx = (*idx + i32::from(IMA_INDEX_TABLE[nibble as usize])).clamp(0, 88);
    nibble
}

/// Encodes one stereo 20ms frame (`samples_per_ch` pairs of `(left, right)` i16 PCM) into a
/// self-healing KRP `OP_AUDIO_FRAME` (`0x13`) binary packet.
pub fn encode_ima_adpcm_packet(
    seq: u32,
    sample_rate: u32,
    left: &[i16],
    right: &[i16],
    state: &mut ImaAdpcmState,
) -> Vec<u8> {
    let n = left.len().min(right.len()).min(4096);
    let payload_len = 8 + n;
    let mut pkt = Vec::with_capacity(16 + payload_len);
    pkt.push(OP_AUDIO_FRAME);
    pkt.push(CODEC_IMA_ADPCM_STEREO);
    pkt.push(2); // stereo
    pkt.push(0);
    pkt.extend_from_slice(&sample_rate.to_le_bytes());
    pkt.extend_from_slice(&seq.to_le_bytes());
    pkt.extend_from_slice(&(n as u16).to_le_bytes());
    pkt.extend_from_slice(&(payload_len as u16).to_le_bytes());

    // Self-healing per-packet predictor header (8 bytes) matching `remoteAudioPlayer.ts`.
    pkt.extend_from_slice(&(state.pred_l as i16).to_le_bytes());
    pkt.push(state.idx_l as u8);
    pkt.push(0);
    pkt.extend_from_slice(&(state.pred_r as i16).to_le_bytes());
    pkt.push(state.idx_r as u8);
    pkt.push(0);

    for i in 0..n {
        let nl = encode_ima_nibble(left[i], &mut state.pred_l, &mut state.idx_l);
        let nr = encode_ima_nibble(right[i], &mut state.pred_r, &mut state.idx_r);
        pkt.push((nl & 0x0f) | ((nr & 0x0f) << 4));
    }
    pkt
}

pub struct AudioCaptureHub {
    enabled: AtomicBool,
    running: AtomicBool,
    shutdown: AtomicBool,
    last_poll_ms: AtomicU64,
    seq: AtomicU32,
    ring: Mutex<VecDeque<(u32, Arc<Vec<u8>>)>>,
    epoch: Instant,
    frame_notify: Arc<tokio::sync::Notify>,
}

impl AudioCaptureHub {
    pub fn new(enabled: bool, frame_notify: Arc<tokio::sync::Notify>) -> Arc<Self> {
        Arc::new(Self {
            enabled: AtomicBool::new(enabled),
            running: AtomicBool::new(false),
            shutdown: AtomicBool::new(false),
            last_poll_ms: AtomicU64::new(0),
            seq: AtomicU32::new(1),
            ring: Mutex::new(VecDeque::with_capacity(RING_CAPACITY)),
            epoch: Instant::now(),
            frame_notify,
        })
    }

    pub fn set_enabled(&self, on: bool) {
        self.enabled.store(on, Ordering::Release);
    }

    pub fn stop(&self) {
        self.shutdown.store(true, Ordering::Release);
    }

    fn elapsed_ms(&self) -> u64 {
        self.epoch.elapsed().as_millis() as u64
    }

    pub fn next_frame(self: &Arc<Self>, after_seq: u32) -> Option<(u32, Arc<Vec<u8>>)> {
        if !self.enabled.load(Ordering::Acquire) || self.shutdown.load(Ordering::Acquire) {
            return None;
        }
        self.last_poll_ms.store(self.elapsed_ms().max(1), Ordering::Release);
        self.ensure_worker_started();

        let ring = self.ring.lock();
        ring.iter()
            .find(|(s, _)| *s > after_seq)
            .map(|(s, p)| (*s, Arc::clone(p)))
    }

    fn ensure_worker_started(self: &Arc<Self>) {
        if self
            .running
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let hub = Arc::clone(self);
        let _ = std::thread::Builder::new()
            .name("deskhub-wasapi".into())
            .spawn(move || {
                #[cfg(target_os = "windows")]
                hub.run_wasapi_loop();
                hub.running.store(false, Ordering::Release);
            });
    }

    fn push_packet(&self, pkt: Vec<u8>) {
        let s = self.seq.fetch_add(1, Ordering::Relaxed);
        let mut ring = self.ring.lock();
        if ring.len() >= RING_CAPACITY {
            ring.pop_front();
        }
        ring.push_back((s, Arc::new(pkt)));
        drop(ring);
        self.frame_notify.notify_waiters();
    }

    #[cfg(target_os = "windows")]
    fn run_wasapi_loop(&self) {
        use windows::Win32::Media::Audio::{
            AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_LOOPBACK,
            IAudioCaptureClient, IAudioClient, IMMDeviceEnumerator, MMDeviceEnumerator,
            WAVEFORMATEX, eConsole, eRender,
        };
        use windows::Win32::System::Com::{
            CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
            CoUninitialize,
        };

        let com_inited = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).is_ok() };
        struct ComGuard(bool);
        impl Drop for ComGuard {
            fn drop(&mut self) {
                if self.0 {
                    unsafe { CoUninitialize() };
                }
            }
        }
        let _com = ComGuard(com_inited);

        let mut adpcm = ImaAdpcmState::default();
        let mut out_l: Vec<i16> = Vec::with_capacity(SAMPLES_PER_FRAME * 2);
        let mut out_r: Vec<i16> = Vec::with_capacity(SAMPLES_PER_FRAME * 2);

        while !self.shutdown.load(Ordering::Acquire) && self.enabled.load(Ordering::Acquire) {
            let now_ms = self.elapsed_ms();
            let last_poll = self.last_poll_ms.load(Ordering::Acquire);
            if last_poll == 0 || now_ms.saturating_sub(last_poll) > 4_000 {
                break;
            }

            let setup_res: Result<(IAudioClient, IAudioCaptureClient, u32, u16, u16, bool), ()> = unsafe {
                let Ok(enumerator): Result<IMMDeviceEnumerator, _> =
                    CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                else {
                    std::thread::sleep(Duration::from_millis(500));
                    continue;
                };
                let Ok(device) = enumerator.GetDefaultAudioEndpoint(eRender, eConsole) else {
                    std::thread::sleep(Duration::from_millis(500));
                    continue;
                };
                let Ok(client): Result<IAudioClient, _> = device.Activate(CLSCTX_ALL, None) else {
                    std::thread::sleep(Duration::from_millis(500));
                    continue;
                };
                let Ok(fmt_ptr) = client.GetMixFormat() else {
                    std::thread::sleep(Duration::from_millis(500));
                    continue;
                };
                let wf: WAVEFORMATEX = *fmt_ptr;
                let sr = wf.nSamplesPerSec.max(8000);
                let ch = wf.nChannels.max(1);
                let bps = wf.wBitsPerSample;
                // WAVE_FORMAT_IEEE_FLOAT = 3, WAVE_FORMAT_EXTENSIBLE = 0xFFFE (default shared mix is 32-bit float)
                let is_float = wf.wFormatTag == 3 || (wf.wFormatTag == 0xFFFE && bps == 32);
                let init_res = client.Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    AUDCLNT_STREAMFLAGS_LOOPBACK,
                    400_000, // 40ms buffer in 100ns units
                    0,
                    fmt_ptr,
                    None,
                );
                CoTaskMemFree(Some(fmt_ptr as *const std::ffi::c_void));
                if init_res.is_err() {
                    Err(())
                } else if let Ok(cap) = client.GetService::<IAudioCaptureClient>() {
                    if client.Start().is_ok() {
                        Ok((client, cap, sr, ch, bps, is_float))
                    } else {
                        Err(())
                    }
                } else {
                    Err(())
                }
            };

            let Ok((client, cap, src_rate, src_ch, src_bps, is_float)) = setup_res else {
                std::thread::sleep(Duration::from_millis(600));
                continue;
            };

            let step = f64::from(src_rate) / f64::from(TARGET_SAMPLE_RATE);
            let mut resample_pos = 0.0_f64;
            let mut src_l: Vec<f32> = Vec::with_capacity(2048);
            let mut src_r: Vec<f32> = Vec::with_capacity(2048);

            while !self.shutdown.load(Ordering::Acquire) && self.enabled.load(Ordering::Acquire) {
                let now_ms = self.elapsed_ms();
                let last_poll = self.last_poll_ms.load(Ordering::Acquire);
                if last_poll == 0 || now_ms.saturating_sub(last_poll) > 4_000 {
                    break;
                }
                std::thread::sleep(Duration::from_millis(8));
                let mut had_error = false;
                loop {
                    let pkt_frames = match unsafe { cap.GetNextPacketSize() } {
                        Ok(n) => n,
                        Err(_) => {
                            had_error = true;
                            break;
                        }
                    };
                    if pkt_frames == 0 {
                        break;
                    }
                    let mut data_ptr = std::ptr::null_mut();
                    let mut num_frames = 0u32;
                    let mut flags = 0u32;
                    if unsafe {
                        cap.GetBuffer(&mut data_ptr, &mut num_frames, &mut flags, None, None)
                    }
                    .is_err()
                    {
                        had_error = true;
                        break;
                    }

                    let is_silent = (flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)) != 0 || data_ptr.is_null();
                    if !is_silent && num_frames > 0 {
                        let ch = usize::from(src_ch);
                        let n = num_frames as usize;
                        if is_float && src_bps == 32 {
                            let samples = unsafe {
                                std::slice::from_raw_parts(data_ptr as *const f32, n * ch)
                            };
                            for f in 0..n {
                                let base = f * ch;
                                let l = samples[base];
                                let r = if ch > 1 { samples[base + 1] } else { l };
                                src_l.push(l);
                                src_r.push(r);
                            }
                        } else if src_bps == 16 {
                            let samples = unsafe {
                                std::slice::from_raw_parts(data_ptr as *const i16, n * ch)
                            };
                            for f in 0..n {
                                let base = f * ch;
                                let l = f32::from(samples[base]) / 32768.0;
                                let r = if ch > 1 {
                                    f32::from(samples[base + 1]) / 32768.0
                                } else {
                                    l
                                };
                                src_l.push(l);
                                src_r.push(r);
                            }
                        }
                    }

                    let _ = unsafe { cap.ReleaseBuffer(num_frames) };

                    // Linearly resample accumulated source samples to 24 kHz stereo
                    while (resample_pos as usize) + 1 < src_l.len() {
                        let idx = resample_pos as usize;
                        let frac = (resample_pos - idx as f64) as f32;
                        let l = src_l[idx] + (src_l[idx + 1] - src_l[idx]) * frac;
                        let r = src_r[idx] + (src_r[idx + 1] - src_r[idx]) * frac;
                        out_l.push((l.clamp(-1.0, 1.0) * 32767.0) as i16);
                        out_r.push((r.clamp(-1.0, 1.0) * 32767.0) as i16);
                        resample_pos += step;
                    }
                    let consumed = (resample_pos as usize).min(src_l.len());
                    if consumed > 0 {
                        src_l.drain(..consumed);
                        src_r.drain(..consumed);
                        resample_pos -= consumed as f64;
                    }

                    while out_l.len() >= SAMPLES_PER_FRAME {
                        let fl: Vec<i16> = out_l.drain(..SAMPLES_PER_FRAME).collect();
                        let fr: Vec<i16> = out_r.drain(..SAMPLES_PER_FRAME).collect();
                        // Skip pure silence frames to save bandwidth when nothing is playing
                        let peak = fl
                            .iter()
                            .chain(fr.iter())
                            .map(|&s| s.unsigned_abs())
                            .max()
                            .unwrap_or(0);
                        if peak > 12 {
                            let s = self.seq.load(Ordering::Relaxed);
                            let pkt = encode_ima_adpcm_packet(
                                s,
                                TARGET_SAMPLE_RATE,
                                &fl,
                                &fr,
                                &mut adpcm,
                            );
                            self.push_packet(pkt);
                        }
                    }
                }
                if had_error {
                    break;
                }
            }
            let _ = unsafe { client.Stop() };
            if self.shutdown.load(Ordering::Acquire) {
                break;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ima_adpcm_packet_matches_frontend_wire_header() {
        let mut st = ImaAdpcmState::default();
        let left = vec![1000i16; SAMPLES_PER_FRAME];
        let right = vec![-1000i16; SAMPLES_PER_FRAME];
        let pkt = encode_ima_adpcm_packet(7, TARGET_SAMPLE_RATE, &left, &right, &mut st);
        assert_eq!(pkt[0], OP_AUDIO_FRAME);
        assert_eq!(pkt[1], CODEC_IMA_ADPCM_STEREO);
        assert_eq!(pkt[2], 2);
        assert_eq!(u32::from_le_bytes(pkt[4..8].try_into().unwrap()), 24_000);
        assert_eq!(u32::from_le_bytes(pkt[8..12].try_into().unwrap()), 7);
        assert_eq!(u16::from_le_bytes(pkt[12..14].try_into().unwrap()), 480);
        assert_eq!(u16::from_le_bytes(pkt[14..16].try_into().unwrap()), 488);
        assert_eq!(pkt.len(), 16 + 488);
    }
}
