//! The narrowband and wideband telephony codecs WebRTC offers besides
//! Opus (Chrome advertises them, so they must decode): G.711 µ-law and
//! A-law (ITU-T G.711, 8 kHz) and G.722 (ITU-T G.722 sub-band ADPCM at
//! 64 kbit/s, 16 kHz audio). Small, royalty-free, pure Rust.

/// A G.711 µ-law sample as a linear 16-bit value.
pub(crate) fn ulaw(code: u8) -> i16 {
    let u = !code;
    let exponent = (u >> 4) & 0x07;
    let mantissa = i32::from(u & 0x0f);
    let magnitude = (((mantissa << 3) + 0x84) << exponent) - 0x84;
    (if u & 0x80 != 0 {
        -magnitude
    } else {
        magnitude
    }) as i16
}

/// A G.711 A-law sample as a linear 16-bit value.
pub(crate) fn alaw(code: u8) -> i16 {
    let a = code ^ 0x55;
    let exponent = (a >> 4) & 0x07;
    let mantissa = i32::from(a & 0x0f);
    let magnitude = if exponent == 0 {
        (mantissa << 4) + 8
    } else {
        ((mantissa << 4) + 0x108) << (exponent - 1)
    };
    // The sign bit set means positive in A-law.
    (if a & 0x80 != 0 {
        magnitude
    } else {
        -magnitude
    }) as i16
}

fn sat(v: i32) -> i32 {
    v.clamp(-32768, 32767)
}

// Tables of ITU-T G.722 (64 kbit/s mode).
const WL: [i32; 8] = [-60, -30, 58, 172, 334, 538, 1198, 3042];
const RL42: [usize; 16] = [0, 7, 6, 5, 4, 3, 2, 1, 7, 6, 5, 4, 3, 2, 1, 0];
const ILB: [i32; 32] = [
    2048, 2093, 2139, 2186, 2233, 2282, 2332, 2383, 2435, 2489, 2543, 2599, 2656, 2714, 2774, 2834,
    2896, 2960, 3025, 3091, 3158, 3228, 3298, 3371, 3444, 3520, 3597, 3676, 3756, 3838, 3922, 4008,
];
const WH: [i32; 3] = [0, -214, 798];
const RH2: [usize; 4] = [2, 1, 2, 1];
const QM2: [i32; 4] = [-7408, -1616, 7408, 1616];
const QM4: [i32; 16] = [
    0, -20456, -12896, -8968, -6288, -4240, -2584, -1200, 20456, 12896, 8968, 6288, 4240, 2584,
    1200, 0,
];
const QM6: [i32; 64] = [
    -136, -136, -136, -136, -24808, -21904, -19008, -16704, -14984, -13512, -12280, -11192, -10232,
    -9360, -8576, -7856, -7192, -6576, -6000, -5456, -4944, -4464, -4008, -3576, -3168, -2776,
    -2400, -2032, -1688, -1360, -1040, -728, 24808, 21904, 19008, 16704, 14984, 13512, 12280,
    11192, 10232, 9360, 8576, 7856, 7192, 6576, 6000, 5456, 4944, 4464, 4008, 3576, 3168, 2776,
    2400, 2032, 1688, 1360, 1040, 728, 432, 136, -432, -136,
];
const QMF: [i32; 12] = [3, -11, 12, 32, -210, 951, 3876, -805, 362, -156, 53, -11];

/// One sub-band's ADPCM predictor state.
#[derive(Debug, Clone, Default)]
struct Band {
    s: i32,
    sp: i32,
    sz: i32,
    r: [i32; 3],
    a: [i32; 3],
    ap: [i32; 3],
    p: [i32; 3],
    d: [i32; 7],
    b: [i32; 7],
    bp: [i32; 7],
    sg: [i32; 7],
    nb: i32,
    det: i32,
}

impl Band {
    /// Block 4 of G.722: reconstruction, pole and zero predictor
    /// adaptation and the next prediction.
    fn update(&mut self, d: i32) {
        // RECONS, PARREC.
        self.d[0] = d;
        self.r[0] = sat(self.s + d);
        self.p[0] = sat(self.sz + d);
        // UPPOL2.
        for i in 0..3 {
            self.sg[i] = self.p[i] >> 15;
        }
        let wd1 = sat(self.a[1] << 2);
        let mut wd2 = if self.sg[0] == self.sg[1] { -wd1 } else { wd1 };
        wd2 = wd2.min(32767);
        let mut wd3 = if self.sg[0] == self.sg[2] { 128 } else { -128 };
        wd3 += wd2 >> 7;
        wd3 += (self.a[2] * 32512) >> 15;
        self.ap[2] = wd3.clamp(-12288, 12288);
        // UPPOL1.
        self.sg[0] = self.p[0] >> 15;
        self.sg[1] = self.p[1] >> 15;
        let wd1 = if self.sg[0] == self.sg[1] { 192 } else { -192 };
        let wd2 = (self.a[1] * 32640) >> 15;
        self.ap[1] = sat(wd1 + wd2);
        let wd3 = sat(15360 - self.ap[2]);
        self.ap[1] = self.ap[1].clamp(-wd3, wd3);
        // UPZERO.
        let wd1 = if d == 0 { 0 } else { 128 };
        self.sg[0] = d >> 15;
        for i in 1..7 {
            self.sg[i] = self.d[i] >> 15;
            let wd2 = if self.sg[i] == self.sg[0] { wd1 } else { -wd1 };
            let wd3 = (self.b[i] * 32640) >> 15;
            self.bp[i] = sat(wd2 + wd3);
        }
        // DELAYA.
        for i in (1..7).rev() {
            self.d[i] = self.d[i - 1];
            self.b[i] = self.bp[i];
        }
        for i in (1..3).rev() {
            self.r[i] = self.r[i - 1];
            self.p[i] = self.p[i - 1];
            self.a[i] = self.ap[i];
        }
        // FILTEP.
        let wd1 = (self.a[1] * sat(self.r[1] + self.r[1])) >> 15;
        let wd2 = (self.a[2] * sat(self.r[2] + self.r[2])) >> 15;
        self.sp = sat(wd1 + wd2);
        // FILTEZ.
        let mut sz = 0;
        for i in (1..7).rev() {
            sz += (self.b[i] * sat(self.d[i] + self.d[i])) >> 15;
        }
        self.sz = sat(sz);
        // PREDIC.
        self.s = sat(self.sp + self.sz);
    }

    /// LOGSCL/SCALEL (low band) or LOGSCH/SCALEH (high band): the new
    /// scale factor from the quantizer's log step `wl`.
    fn scale(&mut self, wl: i32, limit: i32, shift: i32) {
        let wd1 = ((self.nb * 127) >> 7) + wl;
        self.nb = wd1.clamp(0, limit);
        let wd1 = ((self.nb >> 6) & 31) as usize;
        let wd2 = shift - (self.nb >> 11);
        let wd3 = if wd2 < 0 {
            ILB[wd1] << -wd2
        } else {
            ILB[wd1] >> wd2
        };
        self.det = wd3 << 2;
    }
}

/// A G.722 decoder (64 kbit/s: one byte per two 16 kHz samples).
#[derive(Debug, Clone)]
pub(crate) struct G722Decoder {
    low: Band,
    high: Band,
    x: [i32; 24],
}

impl Default for G722Decoder {
    fn default() -> G722Decoder {
        G722Decoder {
            low: Band {
                det: 32,
                ..Band::default()
            },
            high: Band {
                det: 8,
                ..Band::default()
            },
            x: [0; 24],
        }
    }
}

impl G722Decoder {
    /// Decodes `data` into 16 kHz samples (two per byte), appended to
    /// `out` as -1..1 floats.
    pub(crate) fn decode(&mut self, data: &[u8], out: &mut Vec<f32>) {
        for &code in data {
            let ilow = usize::from(code & 0x3f);
            let ihigh = usize::from(code >> 6);
            // Low band: INVQBL, RECONS, LIMIT.
            let wd2 = (self.low.det * QM6[ilow]) >> 15;
            let rlow = (self.low.s + wd2).clamp(-16384, 16383);
            // INVQAL (4-bit quantizer for the predictor), LOGSCL, SCALEL.
            let ilow4 = ilow >> 2;
            let dlow = (self.low.det * QM4[ilow4]) >> 15;
            self.low.scale(WL[RL42[ilow4]], 18432, 8);
            self.low.update(dlow);
            // High band: INVQAH, RECONS, LIMIT, LOGSCH, SCALEH.
            let dhigh = (self.high.det * QM2[ihigh]) >> 15;
            let rhigh = (dhigh + self.high.s).clamp(-16384, 16383);
            self.high.scale(WH[RH2[ihigh]], 22528, 10);
            self.high.update(dhigh);
            // The receive QMF: two output samples.
            self.x.copy_within(2.., 0);
            self.x[22] = rlow + rhigh;
            self.x[23] = rlow - rhigh;
            let (mut xout1, mut xout2) = (0i32, 0i32);
            for i in 0..12 {
                xout2 += self.x[2 * i] * QMF[i];
                xout1 += self.x[2 * i + 1] * QMF[11 - i];
            }
            out.push(sat(xout1 >> 11) as f32 / 32768.0);
            out.push(sat(xout2 >> 11) as f32 / 32768.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn g711_is_the_standard_table() {
        // µ-law: 0xFF and 0x7F are the two zeros, 0x80/0x00 the extremes.
        assert_eq!(ulaw(0xff), 0);
        assert_eq!(ulaw(0x7f), 0);
        assert_eq!(ulaw(0x80), 32124);
        assert_eq!(ulaw(0x00), -32124);
        assert_eq!(ulaw(0xf0), 120);
        // A-law: 0xD5 is +8, 0x55 is -8, 0xAA/0x2A the extremes.
        assert_eq!(alaw(0xd5), 8);
        assert_eq!(alaw(0x55), -8);
        assert_eq!(alaw(0xaa), 32256);
        assert_eq!(alaw(0x2a), -32256);
        // Monotonic over the positive codes.
        let pos: Vec<i16> = (0..128u8).map(|c| ulaw(0xff - c)).collect();
        assert!(pos.windows(2).all(|w| w[0] <= w[1]));
    }

    /// A G.722 encoder (ITU-T G.722, 64 kbit/s), for the round trip.
    struct Encoder {
        low: Band,
        high: Band,
        x: [i32; 24],
    }

    const Q6: [i32; 32] = [
        0, 35, 72, 110, 150, 190, 233, 276, 323, 370, 422, 473, 530, 587, 650, 714, 786, 858, 940,
        1023, 1121, 1219, 1339, 1458, 1612, 1765, 1980, 2195, 2557, 2919, 0, 0,
    ];
    const ILN: [i32; 32] = [
        0, 63, 62, 31, 30, 29, 28, 27, 26, 25, 24, 23, 22, 21, 20, 19, 18, 17, 16, 15, 14, 13, 12,
        11, 10, 9, 8, 7, 6, 5, 4, 0,
    ];
    const ILP: [i32; 32] = [
        0, 61, 60, 59, 58, 57, 56, 55, 54, 53, 52, 51, 50, 49, 48, 47, 46, 45, 44, 43, 42, 41, 40,
        39, 38, 37, 36, 35, 34, 33, 32, 0,
    ];
    const IHN: [i32; 3] = [0, 1, 0];
    const IHP: [i32; 3] = [0, 3, 2];

    impl Encoder {
        fn new() -> Encoder {
            let d = G722Decoder::default();
            Encoder {
                low: d.low,
                high: d.high,
                x: [0; 24],
            }
        }

        fn encode(&mut self, pcm: &[i16]) -> Vec<u8> {
            let mut out = Vec::new();
            for pair in pcm.chunks_exact(2) {
                // Transmit QMF.
                self.x.copy_within(2.., 0);
                self.x[22] = i32::from(pair[0]);
                self.x[23] = i32::from(pair[1]);
                let (mut sumodd, mut sumeven) = (0i32, 0i32);
                for i in 0..12 {
                    sumodd += self.x[2 * i] * QMF[i];
                    sumeven += self.x[2 * i + 1] * QMF[11 - i];
                }
                let xlow = sat((sumeven + sumodd) >> 14);
                let xhigh = sat((sumeven - sumodd) >> 14);
                // Low band: SUBTRA, QUANTL.
                let el = sat(xlow - self.low.s);
                let wd = if el >= 0 { el } else { -(el + 1) };
                let mut i = 1;
                while i < 30 {
                    let wd1 = (Q6[i] * self.low.det) >> 12;
                    if wd < wd1 {
                        break;
                    }
                    i += 1;
                }
                let ilow = if el < 0 { ILN[i] } else { ILP[i] };
                let ril = (ilow >> 2) as usize;
                let dlow = (self.low.det * QM4[ril]) >> 15;
                self.low.scale(WL[RL42[ril]], 18432, 8);
                self.low.update(dlow);
                // High band: SUBTRA, QUANTH.
                let eh = sat(xhigh - self.high.s);
                let wd = if eh >= 0 { eh } else { -(eh + 1) };
                let wd1 = (564 * self.high.det) >> 12;
                let mih = if wd >= wd1 { 2 } else { 1 };
                let ihigh = if eh < 0 { IHN[mih] } else { IHP[mih] };
                let dhigh = (self.high.det * QM2[ihigh as usize]) >> 15;
                self.high.scale(WH[RH2[ihigh as usize]], 22528, 10);
                self.high.update(dhigh);
                out.push(((ihigh << 6) | ilow) as u8);
            }
            out
        }
    }

    #[test]
    fn g722_round_trips_a_tone() {
        // 1 kHz and 5 kHz (the high band) at 16 kHz, half scale.
        let pcm: Vec<i16> = (0..16000)
            .map(|n| {
                let t = n as f64 / 16000.0;
                (8000.0 * (2.0 * std::f64::consts::PI * 1000.0 * t).sin()
                    + 4000.0 * (2.0 * std::f64::consts::PI * 5000.0 * t).sin()) as i16
            })
            .collect();
        let coded = Encoder::new().encode(&pcm);
        assert_eq!(coded.len(), 8000);
        let mut out = Vec::new();
        G722Decoder::default().decode(&coded, &mut out);
        assert_eq!(out.len(), 16000);
        // The codec delays by 22 samples (the two QMFs); compare after it.
        let delay = (0..64)
            .min_by_key(|&d| {
                (1000..15000)
                    .map(|i| {
                        let e = f64::from(pcm[i]) - f64::from(out[i + d]) * 32768.0;
                        (e * e) as i64
                    })
                    .sum::<i64>()
            })
            .unwrap();
        let (mut sig, mut err) = (0.0f64, 0.0f64);
        for i in 1000..15000 {
            let s = f64::from(pcm[i]);
            let e = s - f64::from(out[i + delay]) * 32768.0;
            sig += s * s;
            err += e * e;
        }
        let snr = 10.0 * (sig / err).log10();
        assert!(snr > 20.0, "SNR {snr:.1} dB at delay {delay}");
    }
}
