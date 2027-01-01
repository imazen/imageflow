# Smart Crop Command

Content-aware smart cropping (`smart_crop`) analyzes the decoded image with Pure safe-Rust neural models (`zensally` + `zensally-micro`, zero C++/`tract` dependencies) and/or user-supplied manual focus rectangles, then replaces itself with an optimal `crop` matching the requested aspect ratio.

Requires the default-on `smart-crop` Cargo feature and is governed by `ExecutionSecurity.allow_smart_crop` (set to `false` to deny smart cropping).

### Parameters

* `aspect_w`, `aspect_h` (positive integers) — target crop aspect ratio.
* `focus` — detection strategy:
  * `"auto"` — fuses visual saliency, person segmentation, YuNet face/landmark detection, and any `manual_focus` regions.
  * `"faces"` — prioritizes detected faces with eye/chin margin protection, falling back to `"auto"` when no faces are found.
  * `"saliency"` — lightweight general visual saliency (skips face and person-segmentation models).
  * `"manual_only"` — solves strictly from `manual_focus` regions with zero neural inference.
* `mode`:
  * `"minimal"` — largest crop matching the target aspect ratio ("minimum content removal").
  * `"maximal"` — tighter zoom around the primary subject or focus region (equivalent to RIAPI `c.zoom=true`).
* `manual_focus` (optional array) — percentage-coordinate focus rectangles (`0.0..=100.0`) with optional non-negative `weight`:
  * `x1`, `y1`, `x2`, `y2`, and optional `weight`.

```json
{
  "smart_crop": {
    "aspect_w": 1,
    "aspect_h": 1,
    "focus": "auto",
    "mode": "minimal",
    "manual_focus": [
      { "x1": 20.0, "y1": 15.0, "x2": 60.0, "y2": 75.0, "weight": 2.0 }
    ]
  }
}
```
