//! The Media Foundation H.264 encoder (Windows, WebRTC v3,
//! docs/design-webrtc.md §13.5): the system's software encoder transform
//! (Microsoft's "H264 Encoder MFT"), used synchronously, in low-latency
//! CBR mode, Constrained Baseline, one access unit (Annex B) per picture.
//!
//! Like the decoders it runs in the media process's implicit MTA
//! ([`crate::mf::platform`]).

use windows::Win32::Foundation::VARIANT_TRUE;
use windows::Win32::Media::MediaFoundation::{
    CODECAPI_AVEncCommonMeanBitRate, CODECAPI_AVEncCommonRateControlMode, CODECAPI_AVEncMPVGOPSize,
    CODECAPI_AVEncVideoForceKeyFrame, CODECAPI_AVLowLatencyMode, ICodecAPI, IMFMediaType,
    MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE,
    MF_MT_MPEG2_LEVEL, MF_MT_MPEG2_PROFILE, MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE,
    MFMediaType_Video, MFSampleExtension_CleanPoint, MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG,
    MFT_ENUM_FLAG_LOCALMFT, MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_FLAG_SYNCMFT,
    MFT_REGISTER_TYPE_INFO, MFVideoFormat_H264, MFVideoFormat_I420, MFVideoFormat_IYUV,
    MFVideoInterlace_Progressive, eAVEncCommonRateControlMode_CBR, eAVEncH264VLevel3_1,
    eAVEncH264VProfile_Base, eAVEncH264VProfile_ConstrainedBase,
};
use windows::Win32::System::Variant::{VARIANT, VT_BOOL, VT_UI4};
use windows::core::{GUID, Interface};

use crate::mf::{enumerate_output, friendly_name, platform};
use crate::mf_dec::{Output, Transform, hr_text, sample_bytes};
use crate::video::VideoError;
use crate::vpx_enc::{EncodedVideo, I420};

/// Most outputs taken after one input.
const MAX_OUTPUTS: usize = 16;

fn ui4(v: u32) -> VARIANT {
    let mut x = VARIANT::default();
    // SAFETY: writing the active members of a zeroed VARIANT (`vt` and the
    // matching union field); no resources are owned.
    unsafe {
        let inner = &mut *x.Anonymous.Anonymous;
        inner.vt = VT_UI4;
        inner.Anonymous.ulVal = v;
    }
    x
}

fn boolean(v: bool) -> VARIANT {
    let mut x = VARIANT::default();
    // SAFETY: as in `ui4`.
    unsafe {
        let inner = &mut *x.Anonymous.Anonymous;
        inner.vt = VT_BOOL;
        inner.Anonymous.boolVal = if v {
            VARIANT_TRUE
        } else {
            windows::Win32::Foundation::VARIANT_FALSE
        };
    }
    x
}

fn pack(hi: u32, lo: u32) -> u64 {
    (u64::from(hi) << 32) | u64::from(lo)
}

/// An H.264 encoder for one picture size.
pub(crate) struct H264Encoder {
    t: Transform,
    codec_api: Option<ICodecAPI>,
    width: u32,
    height: u32,
    bitrate: u32,
    input_subtype: GUID,
}

impl H264Encoder {
    pub(crate) fn new(width: u32, height: u32, bitrate: u32, fps: u32) -> Result<Self, String> {
        if width == 0
            || height == 0
            || !width.is_multiple_of(2)
            || !height.is_multiple_of(2)
            || width > 4096
        {
            return Err(format!("unsupported H.264 picture size {width}x{height}"));
        }
        let lib = platform().map_err(|e| e.to_string())?;
        let out = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_H264,
        };
        let flags = MFT_ENUM_FLAG(
            MFT_ENUM_FLAG_SYNCMFT.0 | MFT_ENUM_FLAG_LOCALMFT.0 | MFT_ENUM_FLAG_SORTANDFILTER.0,
        );
        let encoders = enumerate_output(lib, MFT_CATEGORY_VIDEO_ENCODER, &out, flags)
            .map_err(|e| e.to_string())?;
        let mut last = String::from("no H.264 encoder is installed");
        for activate in encoders {
            let name = friendly_name(&activate);
            // SAFETY: a live activation object.
            let transform = match unsafe { activate.ActivateObject() } {
                Ok(t) => t,
                Err(e) => {
                    last = hr_text(&format!("{name}: activation"), &e);
                    continue;
                }
            };
            match Self::configure(
                Transform::wrap(lib, transform, name.clone()),
                width,
                height,
                bitrate,
                fps,
            ) {
                Ok(e) => return Ok(e),
                Err(e) => last = e,
            }
        }
        Err(last)
    }

    fn configure(
        mut t: Transform,
        width: u32,
        height: u32,
        bitrate: u32,
        fps: u32,
    ) -> Result<Self, String> {
        let lib = platform().map_err(|e| e.to_string())?;
        let codec_api = t.raw().cast::<ICodecAPI>().ok();
        if let Some(api) = &codec_api {
            // SAFETY: a live ICodecAPI; the VARIANTs are plain values.
            // Unsupported settings are ignored (the defaults stay).
            unsafe {
                let _ = api.SetValue(&CODECAPI_AVLowLatencyMode, &boolean(true));
                let _ = api.SetValue(
                    &CODECAPI_AVEncCommonRateControlMode,
                    &ui4(eAVEncCommonRateControlMode_CBR.0 as u32),
                );
                let _ = api.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &ui4(bitrate));
                // Key frames only on demand (WebRTC asks with PLI/FIR) and
                // every 3000 frames, like libvpx's kf_max_dist.
                let _ = api.SetValue(&CODECAPI_AVEncMPVGOPSize, &ui4(3000));
            }
        }
        let make_out = |profile: i32| -> windows::core::Result<IMFMediaType> {
            let mt = lib.media_type()?;
            // SAFETY: a fresh media type; plain attribute setters.
            unsafe {
                mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
                mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
                mt.SetUINT32(&MF_MT_AVG_BITRATE, bitrate)?;
                mt.SetUINT64(&MF_MT_FRAME_SIZE, pack(width, height))?;
                mt.SetUINT64(&MF_MT_FRAME_RATE, pack(fps.max(1), 1))?;
                mt.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack(1, 1))?;
                mt.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
                mt.SetUINT32(&MF_MT_MPEG2_PROFILE, profile as u32)?;
                mt.SetUINT32(&MF_MT_MPEG2_LEVEL, eAVEncH264VLevel3_1.0 as u32)?;
            }
            Ok(mt)
        };
        // Encoders take the output type first.
        let mut set: windows::core::Result<()> = Err(windows::core::Error::from_hresult(
            windows::Win32::Foundation::E_FAIL,
        ));
        for profile in [
            eAVEncH264VProfile_ConstrainedBase.0,
            eAVEncH264VProfile_Base.0,
        ] {
            set = make_out(profile).and_then(|mt| {
                // SAFETY: stream 0 of a live transform, a live media type.
                unsafe { t.raw().SetOutputType(0, &mt, 0) }
            });
            if set.is_ok() {
                break;
            }
        }
        set.map_err(|e| hr_text("H.264 output type", &e))?;
        let mut input_subtype = None;
        for subtype in [MFVideoFormat_I420, MFVideoFormat_IYUV] {
            let mt = lib.media_type().map_err(|e| hr_text("media type", &e))?;
            // SAFETY: a fresh media type; plain setters; stream 0 of a live
            // transform.
            let ok = unsafe {
                mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).is_ok()
                    && mt.SetGUID(&MF_MT_SUBTYPE, &subtype).is_ok()
                    && mt.SetUINT64(&MF_MT_FRAME_SIZE, pack(width, height)).is_ok()
                    && mt.SetUINT64(&MF_MT_FRAME_RATE, pack(fps.max(1), 1)).is_ok()
                    && mt
                        .SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
                        .is_ok()
                    && t.raw().SetInputType(0, &mt, 0).is_ok()
            };
            if ok {
                input_subtype = Some(subtype);
                break;
            }
        }
        let input_subtype = input_subtype.ok_or("the H.264 encoder takes no I420 input")?;
        t.read_output_info()?;
        t.start();
        Ok(H264Encoder {
            t,
            codec_api,
            width,
            height,
            bitrate,
            input_subtype,
        })
    }

    pub(crate) fn name(&self) -> &str {
        &self.t.name
    }

    pub(crate) fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    pub(crate) fn set_bitrate(&mut self, bitrate: u32) {
        if bitrate == self.bitrate {
            return;
        }
        self.bitrate = bitrate;
        if let Some(api) = &self.codec_api {
            // SAFETY: a live ICodecAPI; a plain VARIANT.
            let _ = unsafe { api.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &ui4(bitrate)) };
        }
    }

    pub(crate) fn encode(
        &mut self,
        p: &I420<'_>,
        pts_us: i64,
        duration_us: i64,
        keyframe: bool,
    ) -> Result<Vec<EncodedVideo>, VideoError> {
        p.check()?;
        if (p.width, p.height) != (self.width, self.height) {
            return Err(VideoError::new("picture size differs from the encoder's"));
        }
        let _ = self.input_subtype;
        // Packed I420 (IYUV has the same layout).
        let (w, h) = (p.width as usize, p.height as usize);
        let (cw, ch) = (w / 2, h / 2);
        let mut data = Vec::with_capacity(w * h * 3 / 2);
        for (plane, pw, ph) in [(p.y, w, h), (p.u, cw, ch), (p.v, cw, ch)] {
            for row in 0..ph {
                let at = row * plane.1;
                data.extend_from_slice(&plane.0[at..at + pw]);
            }
        }
        if keyframe && let Some(api) = &self.codec_api {
            // SAFETY: a live ICodecAPI; a plain VARIANT.
            let _ = unsafe { api.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &ui4(1)) };
        }
        let sample = crate::mf_dec::input_sample(self.t.lib, &data, pts_us, false)
            .map_err(|e| VideoError::new(hr_text("input sample", &e)))?;
        // SAFETY: a live sample; plain setter (100 ns units).
        let _ = unsafe { sample.SetSampleDuration(duration_us.max(1).saturating_mul(10)) };
        let mut out = Vec::new();
        let mut accepted = self.t.input(&sample).map_err(VideoError::new)?;
        for _ in 0..MAX_OUTPUTS {
            match self.t.output(0).map_err(VideoError::new)? {
                Output::Sample(s) => {
                    let (bytes, _) =
                        sample_bytes(&s).map_err(|e| VideoError::new(hr_text("output", &e)))?;
                    // SAFETY: a live sample from the transform.
                    let key =
                        unsafe { s.GetUINT32(&MFSampleExtension_CleanPoint) }.is_ok_and(|v| v != 0);
                    if !bytes.is_empty() {
                        out.push(EncodedVideo {
                            data: bytes,
                            keyframe: key,
                        });
                    }
                }
                Output::NeedInput => {
                    if accepted {
                        break;
                    }
                    accepted = self.t.input(&sample).map_err(VideoError::new)?;
                    if !accepted {
                        return Err(VideoError::new("the H.264 encoder accepts no input"));
                    }
                }
                Output::StreamChange => {
                    self.t.read_output_info().map_err(VideoError::new)?;
                }
            }
        }
        Ok(out)
    }
}
