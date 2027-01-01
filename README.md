## ![imageflow](https://www.imageflow.io/images/imageflow.svg) optimal images at incredible speeds

[![tests](https://github.com/imazen/imageflow/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/imazen/imageflow/actions/workflows/ci.yml)  [![state: release candidate](https://img.shields.io/badge/state-release%E2%80%93candidate-yellow.svg)](#flaws)

[![Docker Pulls](https://img.shields.io/docker/pulls/imazen/imageflow_tool.svg)](https://hub.docker.com/r/imazen/imageflow_tool/)
[![view releases](https://img.shields.io/badge/-download%20binaries%20for%20windows,%20mac,%20or%20linux-green.svg)](https://github.com/imazen/imageflow/releases) [![license: Choose AGPLv3 or Commercial](https://img.shields.io/badge/license-Choose%20AGPLv3%20or%20Commercial-green.svg)](https://imageresizing.net/pricing)


[Download](https://github.com/imazen/imageflow/releases) blazing fast and [safer](https://cve.mitre.org/cgi-bin/cvekey.cgi?keyword=imagemagick) tools for a modern image workflow.


* **`imageflow_tool`** is a command-line tool for experimenting, running batch jobs, JSON jobs,
or when you want process isolation. Up to 17x faster than ImageMagick. Also produces smaller files at higher quality. [Download](https://github.com/imazen/imageflow/releases) or `docker run imazen/imageflow_tool`.
* **`libimageflow`** is for direct (in-process) use from *your* programming language. See our [**Node bindings**](https://github.com/imazen/imageflow-node),  [**Go bindings**](https://github.com/imazen/imageflow-go), [**Scala bindings**](https://github.com/Dealermade/imageflow-scala), [**Elixir bindings**](https://github.com/naps62/imageflow_ex), or  [**.NET bindings**](https://github.com/imazen/imageflow-dotnet). If we don't already have bindings for your language, consider spending a day to add them. Imageflow has a simple
  C-compatible ABI, of which only 4 methods are needed to implement bindings.
* **[Imageflow.Server](https://github.com/imazen/imageflow-dotnet-server)** is cross-platform and can manipulate images in-flight (e.g.`/bucket/img.jpg?w=200`) for direct use from
HTML. Source images can reside in blob storage, on another server, or on the filesystem. It's a production ready server with excellent hybrid disk caching, support for Azure and Amazon blob storage, and can be easily customized. You can deploy it easily via Docker, on a VM, or via any cloud host. It's also backwards compatible with the ImageResizer API - which is useful, as ImageResizer as been integrated into more than a thousand different CMSes and applications in the last decade.

**[Open an issue](https://github.com/imazen/imageflow/issues/new) to share ideas, feedback, or ask questions. We believe in feedback-driven design, and streamlining real-world usage is the fastest way to a great product.**

[Querystring API Documentation](https://docs.imageflow.io/querystring/introduction.html)

[JSON API Documentation](https://docs.imageflow.io/json/introduction.html)

libimageflow and  imageflow_tool are available as
[self-contained binaries](https://github.com/imazen/imageflow/releases) for Windows, Ubuntu, and Mac. We also offer [Docker images](https://hub.docker.com/r/imazen/imageflow_tool/) for Linux (where glibc and OpenSSL are required).

[We thank our backers on Kickstarter](https://www.kickstarter.com/projects/njones/imageflow-respect-the-pixels-a-secure-alt-to-image/posts/1616122)
and [the many supporters of ImageResizer](https://imageresizing.net) for making this project a reality.
Visit [Imageresizing.net](https://imageresizing.net/pricing) if you need an AGPLv3 exception for commercial use.


## Start with imageflow_tool (recommended)

`imageflow_tool examples --generate` - creates an *examples* directory with JSON jobs and invocation scripts.

You can use command strings that are compatible with [ImageResizer 4 querystrings](https://imageresizing.net/docs/basics):

`imageflow_tool v1/querystring --in source.jpg  --out thumb.jpg --command "width=50&height=50&mode=crop&format=jpg" `

Or submit a JSON job file. JSON jobs can have multiple inputs and outputs, and can represent any kind of operation graph.

The following generates multiple sizes of an image from an example job file:

```
imageflow_tool v1/build --json examples/export_4_sizes/export_4_sizes.json
        --in waterhouse.jpg
        --out 1 waterhouse_w1600.jpg
              2 waterhouse_w1200.jpg
              3 waterhouse_w800.jpg
              4 waterhouse_w400.jpg
        --response operation_result.json
```

By default, imageflow_tool prints a JSON response to stdout. You write this to disk with `--response`.

`--debug-package` will create a .zip file to reproduce problematic behavior with both `v1/build` and `v1/querystring`. Please submit bug reports; we try to make it easy.

## Using Imageflow.Server for dynamic imaging

NOTE: imageflow_server has been removed as the underlying web framework (iron) is abandoned and no longer secure. For the last few years we have suggested moving to the production-ready [Imageflow.Server product](https://github.com/imazen/imageflow-dotnet-server), which also offers docker deployment (but we suggest your own dockerfile to permit configuration)

Now you can edit images from HTML... and use srcset without headache.

```
<img src="http://localhost:39876/demo_images/u3.jpg?w=300" />

<img src="" srcset="    http://localhost:39876/demo_images/u3.jpg?w=300 300w
                        http://localhost:39876/demo_images/u3.jpg?w=800 800w
                        http://localhost:39876/demo_images/u3.jpg?w=1600 1600w" />

```

![Imageflow responsive image workflow](docs/images/imageflow-responsive.svg) ![](https://www.imageflow.io/images/edit-url.gif)


## Using libimageflow from your language

![Using libimageflow directly from your language](docs/images/libimageflow-direct.svg)

* .NET Standard bindings can be found at https://github.com/imazen/imageflow-dotnet
* Node bindings available at https://github.com/imazen/imageflow-node
* Ruby - Basic bindings can be found at https://github.com/imazen/imageflow-ruby
* C and C++ interface is stable - use [bindings/headers/imageflow_default.h](https://github.com/imazen/imageflow/blob/main/bindings/headers/imageflow_default.h) or one of the many alternate conventions provided with each release.
* Rust - Imageflow is written in Rust, so you can use the `imageflow_core` crate, althogh the interfaces are not stable or semver in line with tagged releases (those version numbers are for the C ABI, not the Rust API)
* other languages - Use an [FFI](https://en.wikipedia.org/wiki/Foreign_function_interface) binding-generation tool for your language, and feed it whichever [header file it likes best](https://github.com/imazen/imageflow/tree/main/bindings/headers).

You also may find that `imageflow_tool` is quite fast enough for your needs.

### Crates within this project

* `imageflow_abi` - The stable C ABI of `libimageflow`/`imageflow.dll` (ABI 3.3, backwards-compatible with 3.0–3.2).
  Headers for `libimageflow` are located in `bindings/headers`.
* `imageflow_tool` - The command-line tool (`imageflow_tool_lib` + `imageflow_tool` binary).
* `imageflow` - Convenience crate aggregating the Rust API.
* `imageflow_core` - The main Pure safe-Rust execution engine, graph optimizer, CMS/HDR pipeline, smart cropping, and neural super-resolution/restoration (`#![forbid(unsafe_code)]`).
* `imageflow_types` - Shared JSON/OpenAPI types and security policy definitions.
* `imageflow_helpers` - Common color parsing and utility helpers.
* `imageflow_riapi` - RIAPI and ImageResizer 4 compatibility parsing/layout (zero proc-macro or git deps).

### Key capabilities (ABI 3.3 / Pure safe-Rust)

* **Pure safe-Rust codec stack (zero C/C++ dependencies):** JPEG (`zenjpeg` + `mozjpeg-rs`), PNG (`zenpng` + `zenquant`), WebP (`zenwebp`), GIF (`zengif`), AVIF (`zenavif`), JPEG XL (`zenjxl`), and BMP (`zenbitmaps`). Optional opt-in (default-off) Pure safe-Rust Zen decoders add TIFF/BigTIFF (`tiff` via `zentiff`, including multi-page `page=`/`frame=`; JPEG-compressed TIFF awaits `zenjpeg 0.10.0`), ICO (`ico` via `zenbitmaps`), and DNG/Camera RAW (`raw` via `zenraw`; HEIC is excluded). Build with `--no-default-features --features zen-codecs,smart-crop,zensr,forbid-unsafe` (plus optional `tiff,ico,raw`) to keep `#![forbid(unsafe_code)]` active across every non-FFI workspace crate.
* **HDR CICP tone mapping:** 10/12/16-bit and float PQ (CICP transfer 16) and HLG (transfer 18) inputs (PNG, AVIF, JXL) decode at native precision and tone-map to SDR sRGB via ITU-R BT.2446A and OKLch soft gamut compression (`zenpixels-convert`).
* **Smart cropping (`smart-crop` feature, default on):** Pure safe-Rust saliency, person segmentation, YuNet face detection, and manual focus regions via `zensally` + `zensally-micro`, exposed through `Node::SmartCrop` and ImageResizer `CropAround`/`Faces` querystring keys (`c.focus`, `c.salientareas`, `c.zoom`, `c.finalmode`).
* **Neural ×4 super-resolution & JPEG artifact restoration (`zensr` feature, default on):** Pure safe-Rust CPU ×4 super-resolution via `up.filter=sr` (`Filter::SuperRes`, gated by `max_sr_input_megapixels`, default 2.0 MP) and opt-in JPEG artifact removal via `jpeg.restore=fast|smart` (`DecoderCommand::RestoreJpeg`).
* **Cargo features:** `zen-codecs` (default), `smart-crop` (default), `zensr` (default), opt-in decoders `tiff`, `ico`, and `raw` (all default off), `moxcms` (optional alternative pure-Rust CMS backend alongside default `lcms`), `forbid-unsafe`, `schema-export`, `json-schema`.

# Building from Source

Imageflow compiles with a standard Rust toolchain — no C compiler, NASM, or external system image libraries are required for the Rust crates (`imageflow_core`, `imageflow_tool`, `imageflow`).

1. Install [Rust](https://www.rust-lang.org/tools/install) (stable).
2. Clone and enter this repository:
   `git clone https://github.com/imazen/imageflow.git && cd imageflow`
3. Run `cargo build --release --workspace`
4. Find binaries in `./target/release`

### Useful `cargo` commands

* `cargo test --workspace` — run the workspace test suite
* `cargo build --package imageflow_abi --release` — compile `libimageflow`/`imageflow.dll`
* `cargo build --package imageflow_tool --release` — compile `imageflow_tool(.exe)`
* `cargo check -p imageflow_core --no-default-features --features zen-codecs,smart-crop,zensr,forbid-unsafe` — verify the Pure safe-Rust build
* `cargo doc --no-deps --workspace --release` — generate Rust API docs


## How does one learn image processing for the web?

First, [read High Performance Images](http://shop.oreilly.com/product/0636920039730.do) for context.

There are not many great textbooks on the subject. Here are some from my personal bookshelf. Between them (and Wikipedia) I was able to put together about 60% of the knowledge I needed; the rest I found by reading the source code to [many popular image processing libraries](https://github.com/lilith/imaging-wiki?files=1).

I would start by reading [Principles of Digital Image Processing: Core Algorithms](http://www.amazon.com/gp/product/1848001940?psc=1&redirect=true&ref_=oh_aui_search_detailpage) front-to-back, then [Digital Image Warping](http://www.amazon.com/gp/product/0818689447?psc=1&redirect=true&ref_=oh_aui_search_detailpage).  Wikipedia is also a useful reference, although the relevant pages are not linked or categorized together - use specific search terms, like ["bilinear interpolation"](https://en.wikipedia.org/wiki/Bilinear_interpolation) and ["Lab color space"](https://en.wikipedia.org/wiki/Lab_color_space).

* [Digital Image Warping](http://www.amazon.com/gp/product/0818689447?psc=1&redirect=true&ref_=oh_aui_search_detailpage)
* [Computer Graphics: Principles and Practice in C (2nd Edition)](http://www.amazon.com/gp/product/0201848406?psc=1&redirect=true&ref_=oh_aui_search_detailpage)
* [Principles of Digital Image Processing: Fundamental Techniques](http://www.amazon.com/gp/product/1848001908?psc=1&redirect=true&ref_=oh_aui_search_detailpage)
* [Principles of Digital Image Processing: Core Algorithms](http://www.amazon.com/gp/product/1848001940?psc=1&redirect=true&ref_=oh_aui_search_detailpage)
* [Principles of Digital Image Processing: Advanced Methods](http://www.amazon.com/gp/product/1848829183?psc=1&redirect=true&ref_=oh_aui_search_detailpage)

I have found the source code for OpenCV, LibGD, FreeImage, Libvips, Pixman, Cairo, ImageMagick, stb_image, Skia, and FrameWave is very useful for understanding real-world implementations and considerations. Most textbooks assume an infinite plane, ignore off-by-one errors, floating-point limitations, color space accuracy, and operational symmetry within a bounded region. I cannot recommend any textbook  as an accurate reference, only as a conceptual starting point. [I made some notes regarding issues to be aware of when creating an imaging library](https://github.com/imazen/Graphics-vNext/blob/master/aware.md).

Also, keep in mind that computer vision is very different from image creation. In computer vision, resampling accuracy matters very little, for example. But in image creation, you are serving images to photographers, people with far keener visual perception than the average developer. The images produced will be rendered side-by-side with other CSS and images, and the least significant bit of inaccuracy is quite visible. You are competing with Lightroom; with offline tools that produce visually perfect results. End-user software will be discarded if photographers feel it is corrupting their work.
