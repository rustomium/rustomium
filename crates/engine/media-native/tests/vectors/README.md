# Video test vectors

Official conformance vectors of the bundled decoders, small enough to check
in (82 KB of video in all). Each `<name>.md5` lists the published MD5 of
every decoded frame (Y, U, V planes, rows packed, 16-bit samples
little-endian for high bit depth), which `../video_vectors.rs` compares with
our output. `.gitattributes` keeps them byte-exact.

| File | SHA-256 | Source |
|---|---|---|
| `vp80-00-comprehensive-001.ivf` | `e01278ada71e61d4b6f7b7d6ec1ebf8317d12501400b0ceff639e02d3ce7ccb5` | libvpx test data, as published |
| `vp90-2-05-resize.ivf` | `84a345546e47e37de87d2959347bf731f9f440f9f2ab32bede3f0e416100c585` | libvpx test data, as published |
| `vp90-2-02-size-08x08.ivf` | `429a72389e2254c716b028df963fc102f183d6011b10402aea3ef46ed71140fe` | remuxed from libvpx's `vp90-2-02-size-08x08.webm` (SHA-256 `c21ae0a7f0eae0fce0879133e1d6bcd8be58bb4a06eb324571dd50d3f158115e`) |
| `vp92-2-20-10bit-yuv420.ivf` | `5d935c7762161d6def8821cb7d8747726953eec070b99a66241e5761f49c7b76` | remuxed from libvpx's `vp92-2-20-10bit-yuv420.webm` (SHA-256 `c4b56b148d5039aa824fde3d4877dbd2604d0de7f77af96f4ba1ade537396a38`); VP9 profile 2, 10-bit |
| `av1-1-b8-01-size-16x16.ivf` | `8bb6d2c4bfdddca26815e4545c829c8d25ed11341a8d2858ada792e50e4f1ee9` | AOM test data, as published |
| `av1-1-b8-01-size-66x66.ivf` | `5f9285cbc417b0457c806df9154a1898f0f9ca09066abfdfd828cb3b2ba0371b` | AOM test data, as published |
| `av1-1-b10-24-monochrome.ivf` | `6a1b0729305a167f10737a5375f0570139f055bcd7916df260b653ab2210adc1` | AOM test data, as published; 10-bit monochrome (libaom hashes it as 4:2:0 with mid-grey chroma) |
| `av1-1-b10-23-film_grain-50.ivf` | `c36cf5ab6a2e9e27c212c06863759b60791e3fa681a0800b5d57fd4192ef29cb` | AOM test data, as published; 10-bit with film grain synthesis |

Downloaded on 2026-11-24 from

- libvpx: `https://storage.googleapis.com/downloads.webmproject.org/test_data/libvpx/<name>`
  and `<name>.md5` (the `.md5` of a remuxed vector is the `.webm`'s, unchanged);
- AOM: `https://storage.googleapis.com/aom-test-data/<name>` and `<name>.md5`.

The two remuxed files were rewrapped from WebM into IVF with
`python -I webm2ivf.py <in.webm> <out.ivf>`: the frame data is copied byte
for byte (only the container changes), so the decoded frames and their MD5s
are those of the original vectors, and the test needs only a small IVF
reader.

MD5 SHA-256s: `vp80-00-comprehensive-001.ivf.md5`
`3507e013e1f5b0a2473cb226ef3c9993c583ace34052b356cc1a285e1adf2715`,
`vp90-2-05-resize.ivf.md5`
`3158d3e404f06137bd6d8a9a1ec33ea37ccfad7aea8c9f61fa691ca5ab6e6f7c`,
`vp90-2-02-size-08x08.ivf.md5` (= `.webm.md5`)
`f0c47947c2f5a0a3b455aeffef0ad1a3463e420bb1b9650d8408778d35806ce9`,
`vp92-2-20-10bit-yuv420.ivf.md5` (= `.webm.md5`)
`e177753ed4f53f3aef499a51f4ce022c80661887c61d8976645349918f7ce897`,
`av1-1-b8-01-size-16x16.ivf.md5`
`895afaacb16aa4c5fab46fa66d344fdbb8c2f1befa5cce9e17919b601f89b59f`,
`av1-1-b8-01-size-66x66.ivf.md5`
`c9e5553ef735c82723595ce9317d55e54e0a8c916902960e65a644090fbf5653`,
`av1-1-b10-24-monochrome.ivf.md5`
`ae782416c0bd5e7ee3988e809fca9dc9ac596e683a3486912459238605c1861a`,
`av1-1-b10-23-film_grain-50.ivf.md5`
`d8f94be7e77756b5b117a04df13f1a125201eaab6ee828f78368e237c412d97e`.

## Licenses

- libvpx test vectors (`vp8*`, `vp9*`): BSD-3-Clause, the libvpx license
  (`../../libvpx/LICENSE`, with the patent grant in `../../libvpx/PATENTS`).
- AOM test vectors (`av1-*`): BSD-2-Clause, the libaom license, with the
  Alliance for Open Media Patent License 1.0
  (<https://aomedia.org/license/software-license/>,
  <https://aomedia.org/license/patent-license/>).
