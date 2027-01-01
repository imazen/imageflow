# Using `imageflow_tool`

`imageflow_tool` is the standalone command-line interface for running Imageflow querystring commands, JSON jobs, and diagnostics.

## Querystring jobs (`v1/querystring`)

Run any [RIAPI querystring](querystring/introduction.md) against an input file:

```bash
imageflow_tool v1/querystring \
  --in source.jpg \
  --out thumb.webp \
  --command "w=400&h=400&c.focus=auto&format=webp&webp.quality=82"
```

Use `-` for `--in` or `--out` to stream over stdin/stdout (when `--out -` is used, JSON output is suppressed unless `--response <path>` is specified):

```bash
cat source.jpg | imageflow_tool v1/querystring \
  --in - --out - \
  --command "w=800&mode=max&format=jpg&jpeg.restore=fast" > restored.jpg
```

## JSON jobs (`v1/build`)

Execute a multi-step or multi-output [JSON job](json/introduction.md):

```bash
imageflow_tool v1/build \
  --json examples/export_4_sizes/export_4_sizes.json \
  --in waterhouse.jpg \
  --out 1 waterhouse_w1600.jpg \
        2 waterhouse_w1200.jpg \
        3 waterhouse_w800.jpg \
        4 waterhouse_w400.jpg \
  --response operation_result.json
```

### Common flags

* `--quiet` — suppress printing the JSON response to stdout
* `--response <file>` — write the JSON job result to a file instead of stdout
* `--exit-if-larger-than <limit>` — override the default `100mp`/`10000w`/`10000h` limit (e.g., `20mp`, `4096px`, or `disabled`)
* `--debug-package <dir>` — create a reproducible debug bundle containing inputs, job JSON, and diagnostics
* `--bundle-to <dir>` — copy the job and all referenced files into a self-contained folder

## Examples & Diagnostics

* `imageflow_tool examples --generate` — create an `examples/` directory with sample JSON jobs
* `imageflow_tool diagnose --show-compilation-info` — print build metadata and version info
* `imageflow_tool diagnose --self-test` — run built-in self-tests
