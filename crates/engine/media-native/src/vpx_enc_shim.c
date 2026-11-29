/*
 * rustOmium: a small C shim over libvpx's VP8/VP9 encoders (WebRTC v3,
 * docs/design-webrtc.md section 13.5). The encoder configuration struct
 * (vpx_codec_enc_cfg_t) is large and version specific; filling it here,
 * with libvpx's own headers, keeps its layout out of the Rust side
 * (src/vpx_enc.rs), which only sees the functions below.
 *
 * Settings follow Chromium's real-time WebRTC encoders (LibvpxVp8Encoder,
 * LibvpxVp9Encoder): CBR, no lag, real-time deadline, frame dropping on
 * buffer underflow, speed -6 (VP8) / 7 (VP9), cyclic refresh (VP9 AQ 3).
 */
#include <stdlib.h>
#include <string.h>

#include "vpx/vp8cx.h"
#include "vpx/vpx_encoder.h"

typedef struct rvpx_enc {
  vpx_codec_ctx_t ctx;
  vpx_codec_enc_cfg_t cfg;
  vpx_image_t img;
  vpx_codec_iter_t iter;
} rvpx_enc;

/* Creates an encoder; NULL on failure (*err: the vpx_codec_err_t). */
rvpx_enc *rustomium_vpx_enc_new(int vp9, unsigned w, unsigned h,
                                unsigned kbps, unsigned threads, int *err) {
  vpx_codec_iface_t *iface = vp9 ? vpx_codec_vp9_cx() : vpx_codec_vp8_cx();
  rvpx_enc *e = (rvpx_enc *)calloc(1, sizeof(rvpx_enc));
  vpx_codec_err_t r;
  if (!e) {
    *err = VPX_CODEC_MEM_ERROR;
    return NULL;
  }
  r = vpx_codec_enc_config_default(iface, &e->cfg, 0);
  if (r != VPX_CODEC_OK) {
    *err = (int)r;
    free(e);
    return NULL;
  }
  e->cfg.g_w = w;
  e->cfg.g_h = h;
  e->cfg.g_threads = threads;
  e->cfg.g_timebase.num = 1;
  e->cfg.g_timebase.den = 90000;
  e->cfg.g_lag_in_frames = 0;
  e->cfg.g_error_resilient = vp9 ? 0 : VPX_ERROR_RESILIENT_DEFAULT;
  e->cfg.g_pass = VPX_RC_ONE_PASS;
  e->cfg.rc_end_usage = VPX_CBR;
  e->cfg.rc_target_bitrate = kbps;
  e->cfg.rc_min_quantizer = 2;
  e->cfg.rc_max_quantizer = vp9 ? 52 : 56;
  e->cfg.rc_undershoot_pct = vp9 ? 50 : 100;
  e->cfg.rc_overshoot_pct = 15;
  e->cfg.rc_buf_initial_sz = 500;
  e->cfg.rc_buf_optimal_sz = 600;
  e->cfg.rc_buf_sz = 1000;
  e->cfg.rc_dropframe_thresh = 30;
  e->cfg.rc_resize_allowed = 0;
  e->cfg.kf_mode = VPX_KF_AUTO;
  e->cfg.kf_max_dist = 3000;
  r = vpx_codec_enc_init(&e->ctx, iface, &e->cfg, 0);
  if (r != VPX_CODEC_OK) {
    *err = (int)r;
    free(e);
    return NULL;
  }
  if (vp9) {
    vpx_codec_control(&e->ctx, VP8E_SET_CPUUSED, 7);
    vpx_codec_control(&e->ctx, VP9E_SET_AQ_MODE, 3);
    vpx_codec_control(&e->ctx, VP9E_SET_ROW_MT, 1);
    vpx_codec_control(&e->ctx, VP9E_SET_TILE_COLUMNS,
                      w >= 1280 ? 2 : (w >= 640 ? 1 : 0));
    vpx_codec_control(&e->ctx, VP9E_SET_FRAME_PARALLEL_DECODING, 0);
    vpx_codec_control(&e->ctx, VP9E_SET_NOISE_SENSITIVITY, 0);
  } else {
    vpx_codec_control(&e->ctx, VP8E_SET_CPUUSED, -6);
    vpx_codec_control(&e->ctx, VP8E_SET_NOISE_SENSITIVITY, 0);
    vpx_codec_control(&e->ctx, VP8E_SET_STATIC_THRESHOLD, 1);
    vpx_codec_control(&e->ctx, VP8E_SET_TOKEN_PARTITIONS,
                      VP8_ONE_TOKENPARTITION);
    vpx_codec_control(&e->ctx, VP8E_SET_MAX_INTRA_BITRATE_PCT, 600);
  }
  *err = 0;
  return e;
}

/* Changes the target bitrate (kbit/s). */
int rustomium_vpx_enc_set_rate(rvpx_enc *e, unsigned kbps) {
  e->cfg.rc_target_bitrate = kbps;
  return (int)vpx_codec_enc_config_set(&e->ctx, &e->cfg);
}

/* Encodes one I420 picture of the encoder's size (pts in 1/90000 s). */
int rustomium_vpx_enc_encode(rvpx_enc *e, const unsigned char *y, int ys,
                             const unsigned char *u, int us,
                             const unsigned char *v, int vs, long long pts,
                             unsigned long duration, int force_key) {
  vpx_codec_err_t r;
  memset(&e->img, 0, sizeof(e->img));
  e->img.fmt = VPX_IMG_FMT_I420;
  e->img.w = e->img.d_w = e->cfg.g_w;
  e->img.h = e->img.d_h = e->cfg.g_h;
  e->img.x_chroma_shift = 1;
  e->img.y_chroma_shift = 1;
  e->img.bit_depth = 8;
  e->img.bps = 12;
  e->img.planes[VPX_PLANE_Y] = (unsigned char *)y;
  e->img.planes[VPX_PLANE_U] = (unsigned char *)u;
  e->img.planes[VPX_PLANE_V] = (unsigned char *)v;
  e->img.stride[VPX_PLANE_Y] = ys;
  e->img.stride[VPX_PLANE_U] = us;
  e->img.stride[VPX_PLANE_V] = vs;
  r = vpx_codec_encode(&e->ctx, &e->img, (vpx_codec_pts_t)pts, duration,
                       force_key ? VPX_EFLAG_FORCE_KF : 0, VPX_DL_REALTIME);
  e->iter = NULL;
  return (int)r;
}

/* The next compressed frame of the last encode: 1 with *data/*len/*key
 * set, 0 when there is none. */
int rustomium_vpx_enc_next(rvpx_enc *e, const unsigned char **data,
                           size_t *len, int *key) {
  const vpx_codec_cx_pkt_t *pkt;
  while ((pkt = vpx_codec_get_cx_data(&e->ctx, &e->iter)) != NULL) {
    if (pkt->kind == VPX_CODEC_CX_FRAME_PKT) {
      *data = (const unsigned char *)pkt->data.frame.buf;
      *len = pkt->data.frame.sz;
      *key = (pkt->data.frame.flags & VPX_FRAME_IS_KEY) != 0;
      return 1;
    }
  }
  return 0;
}

void rustomium_vpx_enc_free(rvpx_enc *e) {
  if (e) {
    vpx_codec_destroy(&e->ctx);
    free(e);
  }
}
