# qdw-video-software

Low-latency video encoding of a desktop on the CPU, for hosts without a GPU that encodes: VP9 in
4:2:0 and 4:4:4, with libvpx.

See [`qdw-video`](../encoder/README.md) for the API, and how it is tested.

Building needs libvpx's development files (`libvpx-devel`, `libvpx-dev`) and libclang.
