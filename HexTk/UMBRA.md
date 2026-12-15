# HexTk in Umbra

Umbra links HexTk 0.6.0 into the editor at build time. Installing the development
package alone does not change an existing Umbra executable.

The Umbra source archive includes HexTk and the patched HarfRust shaper. On
Ubuntu 26.04, install librust-serde-json-dev 1.0.145 for built-in audio support.
Extract source.tar.gz and run ./build.sh with stable Rust on Linux to relink
the application. See LICENSE in the HexTk directory for the toolkit license.
