<p align="center">
  <img src="assets/gamenuxs-mark.png" alt="Logo Gamenuxs" width="112" />
</p>

<h1 align="center">Gamenuxs</h1>

<p align="center">Aplikasi desktop Linux untuk menjelajahi katalog game, mengunduh melalui aria2 atau qBittorrent, dan mengelola koleksi game.</p>

<p align="center">
  <a href="https://github.com/Exaltss/Gamenuxs/releases/latest"><img alt="Rilis terbaru" src="https://img.shields.io/github/v/release/Exaltss/Gamenuxs?label=Rilis%20terbaru" /></a>
  <img alt="Rust 2024" src="https://img.shields.io/badge/Rust-2024-b7410e?logo=rust&logoColor=white" />
  <img alt="Antarmuka GTK 4" src="https://img.shields.io/badge/UI-GTK%204-4a86cf" />
  <img alt="Platform Linux" src="https://img.shields.io/badge/Platform-Linux-fcc624?logo=linux&logoColor=black" />
  <a href="LICENSE"><img alt="Lisensi MIT" src="https://img.shields.io/badge/License-MIT-2da44e" /></a>
</p>

Paket siap pasang untuk Arch Linux dan CachyOS x86_64 tersedia di [halaman rilis Gamenuxs](https://github.com/Exaltss/Gamenuxs/releases/latest). Untuk distro Linux lain, ikuti panduan build di bawah.

## Persyaratan

- Linux dengan GTK 4.8 atau lebih baru.
- Rust dan Cargo versi stabil. Edisi Rust yang dipakai proyek ini adalah 2024.
- `pkg-config` dan compiler C/linker untuk membangun dependensi GTK.
- Koneksi internet saat mengunduh dependensi Cargo, gambar, atau informasi terbaru dari katalog.

Untuk paket GTK per distro, lihat [panduan instalasi GTK untuk Linux](https://www.gtk.org/docs/installations/linux/). Pasang Rust melalui [rustup resmi](https://rust-lang.org/install/).

### Debian atau Ubuntu

Gunakan rilis yang menyediakan GTK 4.8 atau lebih baru (Ubuntu 24.04 atau lebih baru):

```sh
sudo apt update
sudo apt install build-essential pkg-config libgtk-4-dev git curl
```

### Fedora

```sh
sudo dnf install gcc pkgconf-pkg-config gtk4-devel git curl
```

### Arch Linux

```sh
sudo pacman -S --needed base-devel pkgconf gtk4 git curl
```

### Pasang Rust

Jika Rust belum tersedia, jalankan pemasang resmi:

```sh
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
source "$HOME/.cargo/env"
rustup default stable
```

Tutup dan buka terminal lagi jika perintah `cargo` belum dikenali.

## Ambil kode sumber dan katalog

Setelah repositori Gamenuxs tersedia di GitHub, unduh seluruh proyek beserta folder `assets`:

```sh
git clone https://github.com/Exaltss/Gamenuxs.git
cd Gamenuxs
```

Cara lain adalah memilih **Code → Download ZIP** di GitHub lalu mengekstrak ZIP tersebut. Pastikan berkas `assets/gamenuxs-catalog.sqlite` ikut terunduh.

Katalog yang dipakai Gamenuxs adalah SQLite di `assets/gamenuxs-catalog.sqlite`. Berkas ini disertakan di proyek dan ditanam ke dalam binary saat build. Jadi, pengguna yang membangun aplikasi dari sumber atau memasang binary rilis tidak perlu mencari katalog dari server lain.

Saat pertama kali dijalankan, aplikasi menyalin katalog bawaan ke:

```text
${XDG_DATA_HOME:-$HOME/.local/share}/gamenuxs/catalog.sqlite
```

Salinan tersebut dipakai untuk pencarian dan filter, serta menerima game baru dari pembaruan katalog. Saat versi katalog paket yang lebih baru dipasang, Gamenuxs menggabungkan entri lokal, tautan, tag, dan preview yang sudah tersimpan ke dalamnya. Pengaturan dan daftar Library disimpan terpisah di:

```text
${XDG_CONFIG_HOME:-$HOME/.config}/gamenuxs/settings.json
${XDG_CONFIG_HOME:-$HOME/.config}/gamenuxs/library.csv
```

Untuk memakai berkas SQLite lain, atur `GAMENUXS_CATALOG_PATH` ke lokasi berkas yang dapat ditulis sebelum menjalankan aplikasi. Aplikasi menambahkan kolom Gamenuxs yang diperlukan ke katalog lama.

Saat memperbarui berkas katalog bawaan proyek, naikkan `user_version` di SQLite dan `PACKAGED_CATALOG_VERSION` di `src/catalog.rs` ke nomor versi yang sama. Entri lokal yang hash-nya belum ada di katalog paket tetap disimpan saat pembaruan.

## Bangun dan jalankan

Dari folder proyek:

```sh
cargo run --release
```

Untuk membuat binary tanpa langsung menjalankannya:

```sh
cargo build --release
```

Binary hasil build berada di `target/release/gamenuxs`.

## Pasang ke menu aplikasi

Setelah build berhasil, pasang binary, ikon, dan pintasan desktop untuk pengguna saat ini:

```sh
install -Dm755 target/release/gamenuxs "$HOME/.local/bin/gamenuxs"
install -Dm644 assets/gamenuxs-logo.png "$HOME/.local/share/icons/hicolor/256x256/apps/gamenuxs.png"
install -Dm644 data/gamenuxs.desktop "$HOME/.local/share/applications/gamenuxs.desktop"
```

Pastikan `$HOME/.local/bin` ada di `PATH`, lalu cari **Gamenuxs** dari menu aplikasi. Untuk menjalankannya dari terminal:

```sh
gamenuxs
```

Untuk menghapus pemasangan aplikasi tersebut:

```sh
rm -f "$HOME/.local/bin/gamenuxs"
rm -f "$HOME/.local/share/applications/gamenuxs.desktop"
rm -f "$HOME/.local/share/icons/hicolor/256x256/apps/gamenuxs.png"
```

Perintah itu hanya menghapus binary dan pintasan. Database, pengaturan, Library, serta file game pengguna tetap berada di folder data masing-masing.

## Mesin unduh dan pemutar game

Pilih mesin unduh di **Setelan**. Pasang salah satu mesin ini terlebih dahulu:

- **aria2**: pasang `aria2`. Gamenuxs menggunakan layanan RPC lokal pada port `6800` dan dapat menjalankan `aria2c` sendiri.
- **qBittorrent**: pasang qBittorrent, aktifkan Web UI, lalu gunakan alamat lokal `127.0.0.1:8080`. Masukkan nama pengguna dan kata sandi Web UI di Setelan Gamenuxs.

Contoh pemasangan mesin unduh:

```sh
# Debian atau Ubuntu
sudo apt install aria2 qbittorrent

# Fedora
sudo dnf install aria2 qbittorrent

# Arch Linux
sudo pacman -S aria2 qbittorrent
```

Untuk memasang arsip game, sistem memerlukan `tar`; arsip `.zpaq` juga memerlukan program `zpaq`. Game Wine dapat dijalankan dengan Proton yang sudah ada, GE-Proton yang dipasang dari Library, atau `umu-run` jika tersedia. Skrip Linux `start*.sh` dijalankan melalui Bash.

Gamenuxs menyimpan unduhan di `~/Games/Gamenuxs` secara bawaan. Lokasi ini dapat diubah di **Setelan**. Unduhan yang dibatalkan mempertahankan file parsial agar dapat dilanjutkan.

Untuk mengaktifkan Web UI qBittorrent, buka **Tools → Options → Web UI**, aktifkan Web UI, pilih port `8080`, atur nama pengguna dan kata sandi, lalu batasi alamat dengar ke `127.0.0.1`. Masukkan kredensial yang sama di Setelan Gamenuxs.

Katalog berisi daftar, informasi, dan tautan game; berkas game tidak disertakan. Ukuran game diunduh kemudian melalui mesin unduh yang dipilih.

## Sumber katalog

Daftar game Gamenuxs bersumber dari 1337x, termasuk unggahan jhoncena141 dan uploader lainnya. Katalog diperbarui otomatis dan hasilnya disimpan di database lokal.

## Pengembangan

```sh
cargo fmt --all
cargo check --all-targets
```

File hasil build, konfigurasi `.env`, database lokal, pengaturan, Library, dan unduhan dikecualikan oleh `.gitignore`. Hanya `assets/gamenuxs-catalog.sqlite` yang sengaja dimasukkan sebagai katalog bawaan proyek.

## Lisensi dan aset

Kode sumber Gamenuxs dilisensikan di bawah MIT; lihat [LICENSE](LICENSE). Lisensi itu tidak mengubah hak atas metadata katalog, tautan, sampul, atau gambar preview yang berasal dari layanan dan pemilik lain. Hak serta ketentuan distribusi aset tersebut mengikuti sumber masing-masing.
