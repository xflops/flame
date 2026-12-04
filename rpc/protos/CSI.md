# Container Storage Interface protocol

`csi.proto` is vendored from the official CSI specification
[v1.11.0](https://github.com/container-storage-interface/spec/blob/v1.11.0/csi.proto).
Only trailing whitespace is removed. The original upstream SHA-256 is
`084208e2655661a752db4e3dd0ea7cbda2a538c886586a1b4115a56028a654dc`.
The upstream Apache-2.0 license is preserved in `CSI-LICENSE`.

Flame currently uses only the Identity and Controller services for shared
filesystem volume lifecycle. Generating a protocol does not enable its other
services, attachment, staging, topology, snapshots, or expansion.
