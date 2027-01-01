## Image Encoding Commands

All codecs in Imageflow are Pure safe-Rust with zero C/C++ dependencies. HDR inputs tagged with CICP PQ (transfer 16) or HLG (transfer 18) metadata (PNG, AVIF, JXL) are automatically decoded at native high precision and tone-mapped to SDR sRGB using ITU-R BT.2446A + OKLch soft gamut compression unless `ignoreicc=true` is set.

* `format=png|gif|jpeg|webp|avif|jxl|auto|keep` determines the output format. Defaults to `keep` (preserve the input format). `format=auto` picks the best enabled format honoring `accept.webp`, `accept.avif`, `accept.jxl`, and `lossless`.
* `qp=lowest|low|medium|good|high|highest|lossless|0..100` sets a codec-agnostic quality profile (`qp.dpr` / `qp.dppx` adjusts quality for display density). Explicit format-specific quality parameters override `qp`.
* `lossless=true|false|keep` requests lossless encoding when supported by the output format (`keep` matches lossless sources).
* `quality=0..100` sets a generic fallback quality value across lossy formats.
* `jpeg.quality=0..100` determines JPEG encoding quality (default `90`).
* `jpeg.progressive=true|false` enables progressive JPEG encoding (default `true` on querystring encodes).
* `jpeg.turbo=true` encodes JPEG faster with libjpeg-turbo-style Huffman tables at the expense of file size.
* `jpeg.li=true` selects the jpegli-style encoder (`zenjpeg`).
* `jpeg.restore=off|fast|smart` runs opt-in neural JPEG artifact restoration on decode before resizing/re-encoding (default `off`).
* `webp.quality=0..100` determines lossy WebP encoding quality.
* `webp.lossless=true|false|keep` enables lossless WebP encoding (default `false`).
* `png.lossless=true|false|keep` disables lossless PNG encoding when `false` (default `true` unless `png.quality` is specified).
* `png.quality=0..100` determines lossy quantized PNG quality (default `100`).
* `png.min_quality=0..100` determines the minimum quantized PNG quality before falling back to lossless (default `0`).
* `png.quantization_speed=1..10` controls quantization speed vs quality.
* `avif.quality=0..100` determines AVIF encoding quality; `avif.speed=3..10` controls encoding speed.
* `jxl.quality=0..100` or `jxl.distance=0..25` determines JPEG XL quality; `jxl.effort=0..7` controls effort; `jxl.lossless=true|false|keep` selects lossless JXL.
