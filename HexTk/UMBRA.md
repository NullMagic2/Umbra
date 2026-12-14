# HexTk in Umbra

This build uses the Rust sources matching libhextk-dev 0.5.0-1+hexface11.1 with the file chooser and clipboard fixes. HexTk 0.5.0 is statically linked. The editor runs without libhextk-dev installed.

The source archive includes HexTk, the patched HarfRust 0.14.0+hex.1, and bitflags 2.13.0 from that package. The Cargo patch selects the supplied HarfRust. Its manifest uses a local path for bitflags so that wxDragon can resolve its separate version.

Extract source.tar.gz to an empty directory and run ./build.sh with stable Rust on Linux to relink the application. See COPYING for HexTk, ../HarfRust/LICENSE for HarfRust and ../bitflags/LICENSE-MIT for bitflags.
