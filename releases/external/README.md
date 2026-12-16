# External packages

Daml packages that others publish and that DecMan uses. This repository has
no source for them, so CI does not rebuild or upgrade-check them the way it
does the DARs in `releases/v1`.

| File                                 | Package                    | Version | Main package id                                                    |
| ------------------------------------ | -------------------------- | ------- | ------------------------------------------------------------------ |
| `canton-signature-request-0.1.0.dar` | `canton-signature-request` | 0.1.0   | `25263afb28a6a832721c69beb36f248002a43b2be8ecdae11ef130f0bbec8996` |

`canton-signature-request` is Digital Asset's package with the
`Signing.Request:SigningRequest` template, in which the dApp keeps its party
proposals. It is licensed under the Apache License 2.0, in `LICENSE`.

`dpm damlc inspect-dar --json <file>` prints a DAR's `main_package_id`.
