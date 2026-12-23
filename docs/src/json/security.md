# Security

If you're getting things like source images, command strings or width/height values from untrusted sources,
it's important to place limits on image sizes, input bytes, and permitted codecs to prevent denial-of-service attacks.

## Per-job `security` vs host-locked context policy (ABI 3.3)

JSON jobs (`v1/build`, `v1/execute`, `v1/get_image_info`, `v1/estimate`) accept an optional `security` object scoped strictly to that single call — inline settings never leak to subsequent jobs on a reused `Context`.

* **Unlocked context (default):** If `v1/context/restrict_security` (or Rust `Context::set_trusted_policy`) has not been called, defaults apply (`max_decode_size`: 12,000×12,000 / 100 MP, `max_frame_size`: 10,000×10,000 / 100 MP, `max_input_file_bytes`: 256 MiB, `max_json_bytes`: 64 MiB, `max_total_file_pixels`: 400 MP, `allow_io_filename`: `false`). Inline scalar limits can raise or lower those defaults for that single job; `allow_io_filename` and `codec_restrictions` remain strictly monotonic (untrusted JSON can never enable filesystem I/O or re-enable denied codecs).
* **Host-locked context:** Call `v1/context/restrict_security` once during context setup to install a monotonic ceiling. Subsequent `v1/context/restrict_security` calls and per-job inline `security` blocks can only narrow that ceiling (`min` on scalars, allowlist intersection, denylist union).
* **Lazy input validation:** `imageflow_context_add_input_buffer` defers magic-byte sniffing and decoder creation until the first probe or execution (`v1/get_image_info`, `v1/execute`, `v1/build`, `v1/estimate`) so per-job security applies before any decoder inspects untrusted bytes.
* **Capabilities & structured errors:** Query static library support at `v1/capabilities` and context-effective support at `v1/context/capabilities`. Failures include optional machine-readable `error_details` (`category_code`, `reason`, `format`, `codec`, `direction`, `limit`, `actual`). Explicit `format: "avif"` / `"jxl"` requests return `format_unsupported` when those encoders are not compiled into the build.

Note that `max_frame_size` also limits the maximum decode and encode size,
so you don't have to specify `max_decode_size` and `max_encode_size` unless they are smaller.

```json
{
  "security": {
    "max_decode_size": {
      "w": 10000,
      "h": 10000,
      "megapixels": 50
    },
    "max_frame_size": {
      "w": 10000,
      "h": 10000,
      "megapixels": 100
    },
    "max_encode_size": {
      "w": 8000,
      "h": 8000,
      "megapixels": 20
    },
    "codec_restrictions": {
      "decode_formats": { "allow": ["@web_classic"] },
      "encode_formats": { "deny": ["avif", "jxl"] }
    }
  }
}
```
