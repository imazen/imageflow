# Decode Command

Typically, you only need to specify the `io_id` of the file you're decoding. 
```json
{
    "decode": {
        "io_id": 0
    }
}
```

However, some decoders accept commands that can be used to speed up the process. 

The following causes the JPEG decoder to spatially downscale - in linear light - while decoding.

The image may not be scaled to the exact size requested, but it will be closer.
```json

{
    "decode": {
      "io_id": 0,
      "commands": [
        {
          "jpeg_downscale_hints": {
            "width": 1600,
            "height": 1600,
            "scale_luma_spatially": true,
            "gamma_correct_for_srgb_during_spatial_luma_scaling": true
          }
        }
      ]
    }
}
```

You can also do this for WebP images, although there is no support for linear light scaling:

```json

{
    "decode": {
      "io_id": 0,
      "commands": [
        {
          "webp_decoder_hints": {
            "width": 1600,
            "height": 1600
          }
        }
      ]
    }
}
```

You can force the color profile to be ignored. 
```json

{
    "decode": {
      "io_id": 0,
      "commands": [
        "discard_color_profile"
      ]
    }
}
```

Or just ignore color profile errors. 
```json

{
    "decode": {
      "io_id": 0,
      "commands": [
        "ignore_color_profile_errors"
      ]
    }
}
```

### HDR CICP Tone Mapping

HDR inputs tagged with CICP PQ (transfer 16) or HLG (transfer 18) — including 16-bit `cICP` PNG, 10-bit PQ AVIF, and Rec.2100 PQ/HLG JXL — are automatically decoded at native high precision and tone-mapped to SDR sRGB via ITU-R BT.2446A and OKLch soft gamut compression. Pass `"discard_color_profile"` to bypass tone mapping.

### Opt-in Neural JPEG Artifact Restoration (`restore_jpeg`)

Requires the default-on `zensr` feature and respects `ExecutionSecurity.allow_jpeg_restoration`. No-op on non-JPEG inputs. Accepted values: `"off"` (default), `"fast"` (realtime ×1 restoration with DCT consistency projection), and `"smart"` (learned pixel + coefficient smart routing).

```json
{
    "decode": {
      "io_id": 0,
      "commands": [
        { "restore_jpeg": "fast" }
      ]
    }
}
```

### Orientation & Multi-Frame / Multi-Page Selection

* `"ignore_exif_orientation"` — disable automatic EXIF/container orientation correction during decode (applies to JPEG, PNG, WebP, AVIF, JXL, and opt-in TIFF/DNG/RAW).
* `{ "select_frame": 2 }` — decode a specific 0-based frame from an animated input (GIF, animated WebP/AVIF), a specific 0-based page from a multi-page TIFF (when compiled with `tiff`), or a specific 0-based icon entry from a multi-size ICO (when compiled with `ico`; default picks the largest area / highest bit depth). Out-of-range indices fail with HTTP 400 (`InvalidArgument`).

### Opt-in Decode Formats (`tiff`, `ico`, `raw`)

When enabled at compile time (all default off):

* **`tiff` (`zentiff`):** Single-page and multi-page TIFF plus BigTIFF (uncompressed, LZW, Deflate, PackBits, Fax, palette, 8/12/16-bit and float; JPEG-compressed TIFF awaits `zenjpeg 0.10.0`).
* **`ico` (`zenbitmaps`):** `.ico` containers containing PNG or 1/4/8/16/24/32-bpp DIB entries with 1-bpp AND-mask alpha compositing.
* **`raw` (`zenraw`):** Adobe DNG and Camera RAW formats (CR2, NEF, ARW, ORF, RAF, RW2, PEF, RWL, MOS), exposed as separate `"dng"` and `"raw"` formats for independent policy control.
