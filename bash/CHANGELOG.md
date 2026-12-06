# Changelog

## 0.1.0

- Calls only the Supermemory v5 `/ns/{namespace}/...` routes and requires `supermemory` 5.x.
- **Breaking:** `createBash` takes `namespace`; `containerTag` is removed. Rename it and keep the same value to read the same files.
- `SupermemoryVolume` exposes `namespace` instead of `containerTag`.
