# qdw-video-vaapi

Low-latency video encoding of a desktop on Intel and AMD GPUs, straight on VA-API: AV1, HEVC and
VP9. A frame in a DMA-BUF is read by the GPU where it is.

See [`qdw-video`](../encoder/README.md) for the API, what each codec does, and how it is tested.

Building needs libva's development files (`libva-devel`, `libva-dev`) and libclang.
