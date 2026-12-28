# Changelog

## 0.1.0

- Calls only the Supermemory v5 `/ns/{namespace}/...` routes.
- **Breaking:** `create_bash` takes `namespace` (positionally or by keyword); the `container_tag` keyword is removed. Keep the same value to read the same files.
- `SupermemoryVolume` exposes `namespace` instead of `container_tag`.
