# Building on a Mac (Apple Silicon) with a Lima VM

The normal build runs in WSL on a PC (see the README's "Build From Source"
and `rtos_core/build_wsl.sh`). This is the equivalent on an Apple Silicon Mac,
used 2026-12-02 to build and deploy the Canaan-alignment changes. It produces
the same two binaries: `rtos_core.elf` (big core, RT-Smart) and
`mujina-minerd` (little core, Linux).

## The one thing that matters: the rtos_core toolchain

`rtos_core.elf` must be built with the **K230 SDK's RT-Smart toolchain**,
`riscv64-unknown-linux-musl-rv64imafdcv-lp64d-20230420` (GCC 12.0.1 20220505,
the same compiler Canaan's `libipcmsg_slave.a` was built with). Kendryte
mirrors it on GitHub:

    https://github.com/kendryte/canmv_k230/releases/download/v1.1/riscv64-unknown-linux-musl-rv64imafdcv-lp64d-20230420.tar.bz2

It unpacks to `riscv64-linux-musleabi_for_x86_64-pc-linux-gnu/`, the
directory name the Makefile expects.

Tried and **do not work** on this device. All compile and link cleanly, with
the same entry point and load segment, but the big core never gets as far as
`run_stage0()` (no new line in `/sharefs/hello.log`), so mujina-minerd blocks
forever in "connecting to rtos_core" and the dashboard sits at "starting":

- upstream musl 1.2.5 + Ubuntu `riscv64-linux-gnu-gcc` 13.3 (the musl.cc
  approach the README mentions);
- RT-Thread's current `riscv64-linux-musleabi_for_x86_64-pc-linux-gnu_251248`
  (GCC 13.2.0) from download.rt-thread.org.

The PC's working build was made with an RT-Smart toolchain reporting
GCC 13.1.1 20230427; the device's `rtos_core.elf` records its path as
`.../nano3s/toolchain/riscv64-linux-musleabi_for_x86_64-pc-linux-gnu/`.

## VM setup (once)

```sh
brew install lima
limactl start --name=nanobuild --vm-type=vz --rosetta --cpus=8 --memory=8 \
    --disk=40 --tty=false template:ubuntu-24.04
limactl shell nanobuild
```

Inside the VM (Ubuntu 24.04 arm64). The RT-Smart toolchain is an x86_64
binary, so it runs under Rosetta and needs the amd64 C runtime:

```sh
sudo apt-get install -y build-essential gcc-riscv64-linux-gnu \
    libc6-dev-riscv64-cross pkg-config rsync curl
# amd64 libs for the x86_64 toolchain (Rosetta)
sudo dpkg --add-architecture amd64
sudo sed -i 's|^Types: deb$|Types: deb\nArchitectures: arm64|' /etc/apt/sources.list.d/ubuntu.sources
printf 'Types: deb\nURIs: http://archive.ubuntu.com/ubuntu/\nSuites: noble noble-updates noble-security\nComponents: main universe\nArchitectures: amd64\nSigned-By: /usr/share/keyrings/ubuntu-archive-keyring.gpg\n' \
    | sudo tee /etc/apt/sources.list.d/amd64.sources
sudo apt-get update && sudo apt-get install -y libc6:amd64 libstdc++6:amd64 zlib1g:amd64 libzstd1:amd64
# Rust
curl -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal
rustup target add riscv64gc-unknown-linux-gnu
```

Vendor libraries: `rtos_core/tools/install_sdk.sh` fetches the RT-Smart
(slave) `libipcmsg.a`; mujina-minerd also needs the Linux (host) one from the
same k230_sdk path (`src/common/cdk/user/component/ipcmsg/host/lib/libipcmsg.a`)
at `rtos_core/vendor/sdk_libs/libipcmsg.a`.

## Layout

`mujina-miner/build.rs` looks for `rtos_core` two directories above the
crate (`<x>/mujina-upstream/mujina-miner` -> `<x>/rtos_core`), so build from a
copy laid out that way:

```sh
mkdir -p ~/b/nano
rsync -a --exclude target --exclude .git /path/to/nano-mujina/ ~/b/nano/mujina-upstream/
ln -sfn ~/b/nano/mujina-upstream/rtos_core ~/b/nano/rtos_core
```

## rtos_core.elf

```sh
cd ~/b/nano/rtos_core
PATH=$HOME/tc/k230rtt/riscv64-linux-musleabi_for_x86_64-pc-linux-gnu/bin:$PATH \
    make CC=riscv64-unknown-linux-musl-gcc
# -> build/rtos_core.elf, ~525KB, `.comment` shows GCC 12.0.1 20220505
```

## mujina-minerd

No static libudev exists for the cross target, so link the repo's
`libudev_stub.c` instead, exposed through a pkg-config file:

```sh
U=$HOME/tc/udevstub; mkdir -p $U/pkgconfig
riscv64-linux-gnu-gcc -O2 -c ~/b/nano/mujina-upstream/libudev_stub.c -o $U/udev.o
riscv64-linux-gnu-ar rcs $U/libudev.a $U/udev.o
printf 'prefix=%s\nlibdir=%s\nName: libudev\nDescription: stub\nVersion: 255\nLibs: -L%s -ludev\nCflags:\n' $U $U $U > $U/pkgconfig/libudev.pc

export CARGO_TARGET_RISCV64GC_UNKNOWN_LINUX_GNU_LINKER=riscv64-linux-gnu-gcc
export CC_riscv64gc_unknown_linux_gnu=riscv64-linux-gnu-gcc
export PKG_CONFIG_ALLOW_CROSS=1 PKG_CONFIG_PATH=$U/pkgconfig
export RUSTFLAGS="-C target-feature=+crt-static -L $U"   # static: device glibc is 2.33
cd ~/b/nano/mujina-upstream/mujina-miner
cargo build --release --target riscv64gc-unknown-linux-gnu --features nano3s --bin mujina-minerd
riscv64-linux-gnu-strip --strip-all -o mujina-minerd.stripped \
    ../target/riscv64gc-unknown-linux-gnu/release/mujina-minerd
```

## Deploy

Pack both into one bundle and upload it from the dashboard's Firmware page
(or `curl -X POST --data-binary @bundle.bin http://<device>/api/v0/firmware/bundle`):

```sh
python3 rtos_core/tools/pack_firmware_bundle.py --out bundle.bin \
    --mujina-minerd mujina-minerd.stripped --rtos-core rtos_core.elf
```

The device keeps the replaced binaries as `<path>.prev` and
`deploy/update_guard.sh` rolls back to them automatically if the miner isn't
healthy within 5 minutes of the reboot (log: `/data/update_guard.log`).
`update_guard.sh` has to be installed once to
`/mntapp/release/linux/app/` along with the updated
`mujina_display_startup.sh` that launches it; firmware older than this change
accepts only `MJBUNDL1` bundles without `--rtos-core`.
