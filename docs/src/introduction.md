# Introduction

Imageflow is a high-performance, Pure safe-Rust image processing engine with zero C/C++ codec dependencies.

* Imageflow can be used as a library (`libimageflow` or [imageflow-dotnet](https://github.com/imazen/imageflow-dotnet))
* Imageflow can be used as a command-line tool for scripting ([imageflow_tool](imageflow_tool.md))
* Imageflow can be used as an HTTP server ([Imageflow.Server](https://github.com/imazen/imageflow-dotnet-server))

All share support for the querystring API ([RIAPI](querystring/introduction.md)).
`libimageflow`, `imageflow-dotnet`, and `imageflow_tool` also support the [JSON API](json/introduction.md).

The querystring API is concise and compatible with ImageResizer 4 URLs, while the JSON API can compose multiple images, run content-aware smart cropping, enforce per-job or host-locked security policies (ABI 3.3), or generate multiple outputs in a single job. You can also embed querystring commands directly inside JSON jobs.

### Highlights

* **Pure safe-Rust codecs:** JPEG, PNG, WebP, GIF, AVIF, JPEG XL, and BMP decoding and encoding by default, plus opt-in Pure safe-Rust decoding for TIFF/BigTIFF (`tiff`), ICO (`ico`), and DNG/Camera RAW (`raw`).
* **Color management & HDR tone mapping:** ICC profiles (RGB, Grayscale, CMYK), PNG `cICP`/`sRGB`/`gAMA`+`cHRM`, and native high-bit-depth PQ/HLG HDR-to-SDR tone mapping via ITU-R BT.2446A + OKLch soft gamut compression.
* **Smart cropping:** Content-aware saliency, person segmentation, face detection, and manual focus rectangles (`c.focus`, `c.salientareas`, `Node::SmartCrop`).
* **Neural upscaling & JPEG restoration:** CPU ×4 super-resolution (`up.filter=sr`) and opt-in neural JPEG artifact removal (`jpeg.restore=fast|smart`).
