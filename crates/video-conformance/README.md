# qdw-video-conformance

The streams of every encoder backend, decoded by reference decoders (FFmpeg, dav1d, libaom,
libvpx, when installed) and compared with what went in, in YUV; and the benchmark. Not
published: it only tests the `qdw-video-*` crates.

```sh
cargo test -p qdw-video-conformance
BENCH_CODEC=hevc cargo run --release -p qdw-video-conformance --example bench
```
