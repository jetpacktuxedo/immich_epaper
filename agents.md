# Agent Instructions

This document contains specific instructions and context to help agents working on this repository avoid common pitfalls encountered during development.

## Cargo Lock File Management
The host machine does not have `cargo` installed. If you need to update the `Cargo.lock` file, do not attempt to run `cargo` directly on the host. Instead, use a Docker container:
`docker run --rm -v $(pwd):/app -w /app rust:1.100.1-slim-trixie cargo update`

## Build Verification
Always verify that your changes don't break the build by using the provided `Dockerfile`. 
Run: `docker build .`
This is the most reliable way to ensure that dependencies and environment-specific issues are resolved.

## Rotation Logic
The system must ensure that an initial image is fetched immediately upon startup, regardless of whether it's using `rotation_cron` or `rotation_interval_secs`.
- Ensure `perform_rotation` is called exactly once before entering the main rotation loop in both `run_cron_rotation` and `rotate` functions.
