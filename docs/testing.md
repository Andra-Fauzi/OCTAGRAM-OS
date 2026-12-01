# Pengujian

Ada dua lapis pengujian yang bisa dijalankan tanpa hardware: uji host kernel
(Rust) dan uji host user (C, memakai runtime OCTAGRAM yang dikompilasi untuk
Linux). Uji runtime OS sebenarnya memerlukan QEMU.

## Uji host kernel

```sh
cargo +nightly test --manifest-path kernel/Cargo.toml \
    --target x86_64-unknown-linux-gnu
```

Kernel dikompilasi dengan `cfg(test)` sehingga bagian yang tidak menyentuh
hardware bisa diuji sebagai binary biasa. Jumlah test dapat berubah seiring
perkembangan branch; cakupan yang sudah ada antara lain:

- ELF loader: validasi header/segmen, penolakan W+X, load bias PIE;
- tata letak stack/ASLR (`stack_layout`, `STACK_RANDOM_PAGES`);
- `validate_user_range`/`validate_mapping_range` dan batas alamat;
- pipe, descriptor, `dup`, `wait_target_matches`, `next_runnable`;
- parser DHCP, pembentukan frame IPv4/UDP, checksum, antrean UDP;
- UDP connect (peer untuk `send`/`recv` dan penyaringan sumber);
- TCP: `retransmit_backoff`, `zero_window_probe_due`, `keepalive_due`;
- futex: `futex_bitset_matches`;
- VFS/RAMFS/devfs, parser FAT32/ext2, shell (parsing perintah dan path);
- helper framebuffer/terminal dan ioctl.

Menambah uji: letakkan `#[cfg(test)] mod tests` di berkas modul, gunakan helper
murni (tanpa alokasi hardware) agar bisa dijalankan di host, dan hindari
ketergantungan pada urutan eksekusi paralel. Uji yang memasang link jaringan
palsu harus memakai `LINK_TEST_LOCK` karena hanya satu link aktif.

## Uji host user

Runtime libc dikompilasi dengan `gcc` host dan dijalankan sebagai program Linux
biasa. Target di `user/Makefile`:

```sh
make -C user scanf-test     # printf/scanf round-trip lewat runtime asli
make -C user cxa-test       # urutan atexit/__cxa_atexit/__cxa_finalize
make -C user resolv-test    # parser /etc/resolv.conf
make -C user ipv6-test      # inet_pton/inet_ntop IPv6 + parser A/AAAA
```

Tekniknya: bagian runtime yang diuji di-link dengan `--gc-sections` dan stub
startup (`scanf_runtime_start.S`) agar syscall OCTAGRAM yang tidak ada di Linux
tidak ikut tertarik. Batasnya: fungsi yang membutuhkan `mmap`/`brk` OCTAGRAM
(mis. `calloc` untuk `getaddrinfo`) tidak bisa diuji di host dan hanya
diverifikasi kompilasi.

## Build yang harus hijau

Perubahan dianggap sehat bila semua perintah ini exit 0 tanpa `error:`:

```sh
make -C user/rust make
make -C user
make -C user dynamic
cargo +nightly fmt --manifest-path kernel/Cargo.toml --check
cargo +nightly test --manifest-path kernel/Cargo.toml --target x86_64-unknown-linux-gnu
make -C kernel KARCH=x86_64
make all
```

Artefak userspace harus dibuat lebih dahulu karena `kernel/src/fs/mod.rs`
memakai `include_bytes!` untuk executable seperti `make.elf`, `tcc.elf`,
dan beberapa demo ELF. Program Rust userspace memerlukan `ld.lld` (paket
Debian/Ubuntu: `lld`).

## Uji di QEMU

- `make run` / `make run-hdd` menjalankan image dengan QEMU (x86_64 default).
- `tools/qemu_syscall_test.py` mengotomatiskan interaksi shell lewat serial
  monitor (`/tmp/mon.sock`) dan menunggu teks tertentu di `/tmp/serial.log`.
- `tools/qemu_tcc_selfhost_test.py` menguji compiler TinyCC native di guest:
  kompilasi dan eksekusi overflow builtins, kompilasi/inspeksi byte XGETBV
  tanpa menjalankan instruksinya, link dan eksekusi bootstrap libm dari
  `libc.a`.
- `tools/qemu_kernel_self_build_test.py` adalah gate M5: di guest ia menjalankan
  `cargo build --offline --locked --target x86_64-unknown-none` atas source
  kernel yang di-stage di `/opt/octagram-self-build` (repo layout utuh plus
  dependency yang di-vendor), lalu mewajibkan exit 0 dan artefak
  `octagram-kernel` non-kosong. Build ini tidak memakai build script maupun
  proc-macro: `kernel/build.rs` dihapus dari tree yang di-stage dan tugasnya
  (link argument + build stamp) pindah ke `.cargo/config.toml`, sedangkan
  `seq-macro` sudah dihapus dari kernel. Linker-nya adalah GNU `ld` native
  hasil `tools/build_binutils_ld_octagram.sh`, di-stage sebagai
  `/toolchain/bin/ld`. Dengan `OCTAGRAM_SELF_BUILD_IMAGE_DEVICE=sata1` harness
  melanjutkan: `mkimage sata1 MKIMAGE-ERASE`, `mount sata1p1 /mnt fat32`, hapus
  `/mnt/boot/kernel` bawaan, `cp` kernel hasil build ke sana, lalu `umount`.
  Karena image `mkimage` hanya punya ESP 80 MiB, kernel hasil build dibatasi
  76 MiB (`OCTAGRAM_SELF_BUILD_KERNEL_MAX_MIB`). `cp` sekarang menyalin per
  potongan 1 MiB, jadi file kernel yang jauh lebih besar dari heap kernel
  (32 MiB) tetap bisa ditulis ke FAT32, dan `mount` menerima nama partisi
  (`sata1p1`), bukan hanya disk utuh.
- Job `qemu-tests` dipisah dari job `disk-image` supaya kegagalan boot tidak
  memaksa build ulang userland, kernel, `ld` native, dan image 3,5 GiB.
  Job build mengunggah `octagram-toolchain-disk` (image `.zst`), `octagram-live-iso`,
  dan `octagram-boot-assets` (`kernel/kernel`, `limine/BOOTX64.EFI`); job tes
  mengunduhnya, lalu `Re-run failed jobs` hanya mengulang job tes. Build `ld`
  native juga di-cache (`octagram-ld-<hash script>`) dan dilewati bila
  `build/toolchain/binutils-octagram/bin/ld` sudah ada, sedangkan sysroot
  diambil dari artifact `octagram-sysroot` milik preflight.
- `tools/qemu_self_built_image_boot_test.py` adalah fase kedua gate yang sama:
  boot image yang ESP-nya sudah ditimpa kernel hasil build guest, lalu wajibkan
  banner `OCTAGRAM-OS kernel v... rev=self-build` (stamp dari
  `.cargo/config.toml` staging) dan shell prompt. Stamp itu tidak pernah dicetak
  kernel asli, jadi lolosnya tes berarti kernel yang boot benar-benar hasil
  kompilasi di dalam OCTAGRAM. Env: `SERIAL`, `OCTAGRAM_BOOT_TIMEOUT` (3600),
  `OCTAGRAM_EXPECT_STAMP` (`rev=self-build`).
- Timeout QEMU dinaikkan karena guest berjalan di TCG: `OCTAGRAM_BOOT_TIMEOUT`
  (600), `OCTAGRAM_EXEC_TIMEOUT` (7200 untuk self-build, 1800 untuk smoke),
  `OCTAGRAM_IMAGE_TIMEOUT` (5400), `OCTAGRAM_COPY_TIMEOUT` (3600), fase boot
  kedua 3600, dan job `disk-image`/`qemu-tests` 300/350 menit.
- `tools/build_binutils_ld_octagram.sh` membangun bfd/opcodes/ld binutils 2.42
  untuk `x86_64-unknown-octagram` memakai sysroot, driver
  `user/toolchain/bin/x86_64-octagram-gcc`, dan `user/linker.ld`. Hasilnya
  diverifikasi sebagai ELF64 `ET_EXEC` statis tanpa `PT_INTERP`/`PT_DYNAMIC`.
  Jalankan `make -C user sysroot` lebih dahulu; script memakai
  `--allow-multiple-definition` karena libiberty membawa getopt/fnmatch sendiri
  dan `MAKEINFO=true` karena host tidak selalu punya texinfo.
- `tools/qemu_root_selection_test.py` memeriksa device root yang dipilih kernel
  dari log serial (`[rootfs] persistent EXT2 root selected from ...`). Jalankan
  dengan `SERIAL=... EXPECT_ROOT=usb0p2` (atau `sata0p2`); device lain selain
  `EXPECT_ROOT`, termasuk fallback `volatile RAMFS`, membuat tes gagal. CI
  memakainya dua kali: ISO boot dengan image hasil `install-disk.sh` hanya di
  `usb-storage` (harus `usb0p2`), lalu dengan instalasi SATA ditambahkan (harus
  `sata0p2`) untuk membuktikan SATA tetap menang.
- `tools/qemu_ext2_persistence_test.py` menguji penyimpanan source di EXT2:
  format disk kedua dengan `mkfs.ext2` native, mount, tulis berkas, pipeline,
  redirection, `mv`, unmount, `system_reset` lewat monitor, lalu mount ulang
  dan membaca kembali isi berkas yang sama. Jalankan QEMU dengan disk kedua
  dan monitor socket, misalnya
  `-drive file=/tmp/ext2-test.img,if=none,id=ext2,format=raw
  -device ide-hd,drive=ext2,bus=ide.1 -monitor unix:/tmp/mon-ext2.sock,server,nowait`,
  lalu `DISK=sata1 python3 tools/qemu_ext2_persistence_test.py` (sesuaikan
  `DISK` dan `MON`/`SERIAL` dengan konfigurasi QEMU).
- `tools/cpython_port.py` membantu workflow port CPython.

Uji di QEMU memerlukan image, OVMF, dan perangkat yang sesuai; perilaku driver
atau jaringan nyata tidak bisa disimpulkan dari uji host.

Cakupan uji host untuk kesalahan memori sengaja dibatasi pada jalur yang tidak
menyentuh page table: batas `validate_user_range`/`validate_mapping_range`,
penolakan `PT_LOAD` tidak valid oleh `parse`, dan pembulatan `mapping_size`.
Page fault sungguhan, akses ke mapping yang sudah di-`munmap`, dan isolasi
lintas proses hanya bisa dibuktikan di QEMU karena memerlukan CR3 dan frame
allocator nyata.

## Direktori `tests/`

Direktori `tests/` (symlink `Makefile` ke direktori TinyCC sementara) sudah
dihapus dari repo karena menunjuk path `/tmp` yang tidak ada pada clean
checkout. Suite uji yang berlaku untuk OCTAGRAM adalah unit test kernel/libc,
`tools/qemu_*_test.py`, dan workflow CI di
`.github/workflows/posix-core-stage1.yml`; jangan menganggap suite uji upstream
TinyCC sebagai cakupan uji kernel.

## Yang belum tercakup

- Perilaku runtime penuh (scheduler, sinyal, dlopen, TCP, keepalive, futex
  bitset) hanya diverifikasi kompilasi dan uji helper.
- Workflow GitHub Actions ada di `.github/workflows/posix-core-stage1.yml`;
  jalur QEMU smoke test hanya menjalankan `syscall-compat-demo` setelah build
  sebelumnya sukses. Ini bukan pengujian seluruh POSIX API atau semua driver
  pada hardware fisik.
- Tanpa fuzzing untuk parser FAT32/ext2/DHCP/DNS.
- Tanpa pengukuran performa atau regression benchmark.


## Shared libc thread-state regression

Build the dynamically linked userland examples:

```sh
make -C user dynamic
```

Copy `shared_errno_demo.elf`, `ld-octagram.so`, and `liboctagram.so` into
the target image (the executable expects `/lib/ld-octagram.so` and
`/lib/liboctagram.so`). Run:

```text
run /bin/shared_errno_demo.elf
```

Expected output:

```text
shared errno/h_errno + allocator: PASS
```

This QEMU/runtime test checks independent `errno` and `h_errno` values for
two threads while the shared allocator services concurrent allocations and
frees. It must be run on OCTAGRAM because the accessors use the OCTAGRAM
thread/process ID syscalls.


## POSIX thread-specific data regression

`make -C user` builds `thread_tsd_demo.elf`. Run it on OCTAGRAM:

```text
run /bin/thread_tsd_demo.elf
```

Expected output:

```text
pthread TSD isolation and destructors: PASS
```

The test checks that two threads can store different values under the same
key, that the main thread's value remains isolated, and that key destructors may repopulate a value and run again on a later
POSIX destructor iteration.


The `posix_spawn_demo` also appends twelve file actions to one action object,
exercising dynamic growth beyond the former fixed eight-action limit, and
checks the 4095-byte `addopen` path bound.


## Thread stack attributes

`thread_demo.elf` initializes a `pthread_attr_t`, configures a 96 KiB
stack, reads the value back, and creates both workers with that attribute.
Run `run /bin/thread_demo.elf`; expected output is
`preemptive threads and TLS passed`.


## Uji integrasi driver

Pengujian driver perlu dibagi menjadi:

1. **Host unit test** untuk parser descriptor, BAR size/address helper,
   register encoding, state machine, batas panjang/alignment, dan error handling
   menggunakan fake register/device. Tes ini tidak membuktikan hardware hidup.
2. **Build bare-metal** untuk memastikan unsafe/register path bisa dikompilasi
   pada target kernel.
3. **QEMU** untuk controller/peripheral yang diemulasikan; catat konfigurasi
   QEMU dan model device yang digunakan.
4. **Hardware fisik** untuk fitur yang perilakunya bergantung firmware, power
   sequencing, DMA/IOMMU, interrupt routing, atau implementasi controller
   nyata.

Saat ini workflow CI menjalankan smoke test syscall kompatibilitas otomatis
setelah seluruh build berhasil. Pengujian khusus USB hotplug, seluruh alur
Mass Storage, Wi-Fi QCA9377, dan kompatibilitas seluruh perangkat fisik tetap
memerlukan pengujian terarah. Jangan mengartikan CI build sukses sebagai bukti
seluruh kelas perangkat bekerja.
