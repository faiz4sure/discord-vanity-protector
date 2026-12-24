# Building and Compilation Guide

This guide covers prerequisites, release compilation, dual artifact output, linting checks, and cross-compilation for the Discord Vanity Protector (DVP) engine.

## 1. Prerequisites

### System Requirements

- Rust toolchain: **Rust 1.98.0+** (stable channel) with `cargo`, `clippy`, and `rustfmt`. DVP uses Rust 2024 edition features and pins `rama = "=0.5.0"` with vendored BoringSSL (`boring`), QUIC/HTTP/3 (`quic`), and WebSocket (`ws`) support.
- C11 and C++17 compiler: GCC 10+ or Clang 14+ on Linux and macOS, or MSVC from Visual Studio 2022+ with Windows 10 SDK 2104+ on Windows.
- CMake: **CMake 3.22+** (required by vendored BoringSSL via `rama`'s `boring` feature).
- `libclang` (Clang 9.0+): required at build time by `bindgen` to generate BoringSSL FFI bindings.
- Build generator: `make` or `ninja` (`ninja` is recommended for faster parallel compilation of BoringSSL's C/C++ translation units).
- Windows x86/x86_64 only: **NASM** (required by BoringSSL for assembly targets on Windows).

OpenSSL development headers (`libssl-dev` / `openssl-devel`) and Perl are not required. DVP links vendored BoringSSL through `rama` rather than system OpenSSL.

### Platform-Specific Setup

#### Ubuntu / Debian

```bash
sudo apt-get update
sudo apt-get install -y build-essential cmake ninja-build clang libclang-dev
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
source "$HOME/.cargo/env"
rustup component add clippy rustfmt
```

#### Fedora / RHEL

```bash
sudo dnf install -y gcc gcc-c++ make cmake ninja-build clang clang-devel
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
source "$HOME/.cargo/env"
rustup component add clippy rustfmt
```

#### Arch Linux

```bash
sudo pacman -Syu --needed base-devel cmake ninja clang rustup
rustup default stable
rustup component add clippy rustfmt
```

#### macOS (Apple Silicon / Intel)

```bash
xcode-select --install
brew install cmake ninja
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
source "$HOME/.cargo/env"
rustup component add clippy rustfmt
```

#### Windows (MSVC Toolchain)

1. Install [Visual Studio 2022+ Build Tools](https://visualstudio.microsoft.com/visual-cpp-build-tools/) with the "Desktop development with C++" workload and Windows 10 SDK 2104 or later.
2. Install CMake 3.22+, LLVM (for `libclang`), and NASM:
   ```powershell
   winget install Kitware.CMake LLVM.LLVM NASM.NASM
   ```
   Set `LIBCLANG_PATH` to the LLVM `bin` directory (for example, `C:\Program Files\LLVM\bin`) so `bindgen` can locate `libclang.dll`.
3. Install Rust 1.98.0+ via [rustup.rs](https://rustup.rs/) and add the lint/format components:
   ```powershell
   rustup component add clippy rustfmt
   ```

## 2. Release Compilation

To compile DVP with full release optimizations:

```bash
cargo build --release
```

### Speeding Up Clean Builds (`btls-sys`)

Compiling vendored BoringSSL accounts for most of a clean build. If you use `sccache` or `ccache`, `btls-sys` automatically reuses `RUSTC_WRAPPER` when it points to `sccache` or `ccache`, or you can set it explicitly for BoringSSL:

```bash
export RUSTC_WRAPPER=sccache
# Or for BoringSSL C/C++ units only:
export BORING_BSSL_COMPILER_LAUNCHER=sccache
```

### Compiler Profile (`Cargo.toml`)

The release profile in `Cargo.toml` optimizes for low-latency I/O and small binary size:

```toml
[profile.release]
opt-level = 3        # Maximum compiler optimizations (-O3)
lto = "fat"          # Full Link-Time Optimization across all crates
codegen-units = 1    # Single codegen unit for aggressive inlining
panic = "abort"      # Drops unwinding tables and shrinks binary size
strip = true         # Strips debug symbols from release binaries
```

### Global Allocator (`mimalloc`)

The standalone binary (`src/main.rs`) installs `mimalloc` (`0.1.52`, `default-features = false`) as the global allocator to avoid allocator lock contention during Gateway JSON parsing and async socket work:

```rust
use mimalloc::MiMalloc;

#[global_allocator]
static GLOBAL: MiMalloc = MiMalloc;
```

## 3. Dual Artifact Generation

DVP builds both a standalone executable and a C-compatible shared library from the same crate (`Cargo.toml`):

```toml
[lib]
name = "dvp"
crate-type = ["rlib", "cdylib"]
```

Running `cargo build --release` writes both outputs to `target/release/`:

| Platform | Standalone Executable | Dynamic Shared Library (C FFI) |
| :--- | :--- | :--- |
| Linux (`x86_64` / `aarch64`) | `target/release/dvp` | `target/release/libdvp.so` |
| Windows (`x86_64`) | `target/release/dvp.exe` | `target/release/dvp.dll` |
| macOS (`aarch64` / `x86_64`) | `target/release/dvp` | `target/release/libdvp.dylib` |

The standalone binary runs the Tokio runtime directly against `config.toml`. The shared library exports `dvp_start(const char *config_path)` for the Python (`main.py`), Node.js (`index.js`), and Bun (`bun.ts`) wrappers, or any other C FFI host.

## 4. Code Quality and Formatting

CI (`.github/workflows/ci.yml`) runs formatting and Clippy checks on every push and pull request.

### Formatting Verification

Check formatting against `rustfmt.toml`:

```bash
cargo fmt --check
```

Format files in place:

```bash
cargo fmt
```

### Clippy Linting

Run Clippy across all targets with warnings denied:

```bash
cargo clippy --all-targets -- -D warnings
```

Thresholds configured in `.clippy.toml`:

- `cognitive-complexity-threshold = 30`
- `too-many-lines-threshold = 500`
- `too-many-arguments-threshold = 8`

## 5. Cross-Compilation Workflows

### Supported Target Triples

| Target Triple | Target Platform | Architecture |
| :--- | :--- | :--- |
| `x86_64-unknown-linux-gnu` | Linux (Ubuntu, Debian, Arch, Fedora) | 64-bit x86 |
| `aarch64-unknown-linux-gnu` | Linux ARM64 (Raspberry Pi, Graviton, PRoot) | 64-bit ARM |
| `x86_64-pc-windows-msvc` | Windows (MSVC ABI) | 64-bit x86 |
| `x86_64-pc-windows-gnu` | Windows (MinGW ABI) | 64-bit x86 |
| `aarch64-apple-darwin` | macOS Apple Silicon | 64-bit ARM |
| `x86_64-apple-darwin` | macOS Intel | 64-bit x86 |

### Cross-Compiling for Linux ARM64 (`aarch64-unknown-linux-gnu`)

From an Ubuntu/Debian `x86_64` host (matching `.github/workflows/release.yml`):

```bash
sudo apt-get update
sudo apt-get install -y gcc-aarch64-linux-gnu g++-aarch64-linux-gnu cmake ninja-build clang libclang-dev
rustup target add aarch64-unknown-linux-gnu

CC_aarch64_unknown_linux_gnu=aarch64-linux-gnu-gcc \
CXX_aarch64_unknown_linux_gnu=aarch64-linux-gnu-g++ \
AR_aarch64_unknown_linux_gnu=aarch64-linux-gnu-ar \
CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-linux-gnu-gcc \
cargo build --release --target aarch64-unknown-linux-gnu
```

Setting `CC`, `CXX`, and `AR` for the target is required so CMake compiles vendored BoringSSL with the ARM64 cross-toolchain rather than the host compiler. Outputs land in `target/aarch64-unknown-linux-gnu/release/dvp` and `target/aarch64-unknown-linux-gnu/release/libdvp.so`.

### Cross-Compiling for Windows (`x86_64-pc-windows-gnu`) via MinGW

From a Linux host:

```bash
sudo apt-get install -y mingw-w64 cmake ninja-build clang libclang-dev
rustup target add x86_64-pc-windows-gnu

cargo build --release --target x86_64-pc-windows-gnu
```

### Cross-Compiling with `cargo-zigbuild`

`cargo-zigbuild` lets you target older glibc baselines without installing separate GNU cross-toolchains:

```bash
pip install cargo-zigbuild
rustup target add aarch64-unknown-linux-gnu x86_64-unknown-linux-gnu x86_64-pc-windows-gnu

cargo zigbuild --release --target aarch64-unknown-linux-gnu.2.17
cargo zigbuild --release --target x86_64-unknown-linux-gnu.2.17
cargo zigbuild --release --target x86_64-pc-windows-gnu
```

### Cross-Compiling with `cross` (Docker)

```bash
cargo install cross --git https://github.com/cross-rs/cross

cross build --release --target aarch64-unknown-linux-gnu
cross build --release --target x86_64-pc-windows-gnu
```
