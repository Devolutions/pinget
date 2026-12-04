# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.15.1](https://github.com/Devolutions/pinget/compare/pinget-publisher-v0.15.0...pinget-publisher-v0.15.1) - 2026-12-04

### Other

- updated the following local packages: pinget-core

## [0.15.0](https://github.com/Devolutions/pinget/releases/tag/pinget-publisher-v0.15.0) - 2026-12-04

### Added

- *(publisher)* split MSIX packaging and external signing ([#70](https://github.com/Devolutions/pinget/pull/70))
- *(publisher)* support modern WinGet manifest schemas and vendor static feed workflow ([#69](https://github.com/Devolutions/pinget/pull/69))

### Other

- Integrate psign 0.10.0 libraries for verification, built-in signing, and static source pinning ([#77](https://github.com/Devolutions/pinget/pull/77))
- Prototype Homebrew formula bottles over signed static brew.msix source ([#74](https://github.com/Devolutions/pinget/pull/74))
- Fix 100 correctness defects in Rust and C# (waves 13–22) ([#73](https://github.com/Devolutions/pinget/pull/73))
- bump version to 0.15.0 ([#71](https://github.com/Devolutions/pinget/pull/71))
- Fix 120 correctness and security defects in Rust and C# (12 waves) ([#68](https://github.com/Devolutions/pinget/pull/68))
- *(release)* prepare Pinget 0.14.1 ([#65](https://github.com/Devolutions/pinget/pull/65))
- *(release)* prepare for publishing ([#63](https://github.com/Devolutions/pinget/pull/63))
- Replace makeappx and signtool with in-process MSIX writing and psign-tool ([#60](https://github.com/Devolutions/pinget/pull/60))
- Add native WinGet preindexed repository publishers in Rust and C# ([#59](https://github.com/Devolutions/pinget/pull/59))

## [0.14.0](https://github.com/Devolutions/pinget/releases/tag/pinget-publisher-v0.14.0) - 2026-11-05

### Other

- Replace makeappx and signtool with in-process MSIX writing and psign-tool ([#60](https://github.com/Devolutions/pinget/pull/60))
- Add native WinGet preindexed repository publishers in Rust and C# ([#59](https://github.com/Devolutions/pinget/pull/59))
