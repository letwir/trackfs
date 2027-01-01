
# trackfs (fork)
Unicode対応、flac1.5.0にあわせて変更を施したtrackfsです。  
埋め込みCUEを含むflacを、FUSEを使って **1曲ごとの仮想 flac ファイル** として扱えます。
  
## 何これ？
「1アルバム1ファイル」形式のflacを  
FUSEを使って、**1曲ずつの仮想ファイルとして見せる**ツールです。
## これ要る？
埋め込みCUE対応のアプリが少ないので困った。  
この方法ならEmbyやNavidromeも1アルバム1ファイルで保管してても曲ごと認識してくれる。  
## 動くとどうなる？
指定したフォルダに曲ごとにファイルが見えるようになる。  
これはffmpegやmetaflacで認識できるが本体はtrackfsが読んでいる所にある。   
なのでFUSE先のディスク消費は無い。
```text
ファイル名.#-#.02.タイトル名.flac
```
  
## フォークで変えた所
* 英数字以外全部_に変換されてたのでUnicodeに対応した。  
* flac1.5.0に対応してflac切り出しもマルチスレッドで処理。  
* (`dev-rust`) Rust ネイティブ FUSE バックエンド (`--backend auto|rust|python`) を追加。Linux では既定の `auto` で `trackfs-plan mount` を使用し、対応 FLAC はオンデマンド `read_at()` により一時ファイル不要で配信、`notify_inval_inode` 通知、128 MiB トラックキャッシュ予算、Unicode および Shift-JIS / EUC-JP / ISO-2022-JP の CUE に対応。
* (`dev-rust`) 永続 SQLite WAL サイズインデックス (`--index-db /var/lib/trackfs/index.sqlite3`) に対応。ソースおよびマウント先外の `0700` 専用ディレクトリに配置可能。
* (`dev-rust`) Pure-Rust FLAC フレーム再利用 (`--reuse-frames`) に対応。外部 `flac` デコードサブプロセスなしで切り出し、WAVE / 8-bit / 16 サンプル未満のカットは自動でフォールバック。
  
## 使い方
> [!NOTE]
> Docker は CI でビルド・CLI・一時 FUSE マウントを検証します。本番への適用は別途行ってください。
### インストール  
```bash
# flac1.5.0のビルド(Ubuntu 24.04は必要。25以降は不要)
apt-get -y install build-essential git cmake doxygen mandoc
git clone https://github.com/xiph/flac.git -b 1.5.0
cd flac
git clone https://github.com/xiph/ogg.git
echo -e "\ntarget_link_libraries(replaygain_analysis m)" >> src/share/replaygain_analysis/CMakeLists.txt
make -j $(nproc)
make install
apt-get -y purge build-essential git cmake doxygen mandoc
apt-get clean
  
# trackfsの依存インストール
# Rust ネイティブ FUSE バックエンドには fuse3 (fusermount3) が必要です（--backend python 互換には fuse / libfuse-dev を併用）
apt-get -y install python3 python3-pip fuse3 fuse libfuse-dev
  
# trackfsのインストール (dev-rust ブランチ: trackfs + trackfs-plan をビルド)
pip install git+https://github.com/letwir/trackfs.git@dev-rust
# または通常ブランチ
pip install git+https://github.com/letwir/trackfs/
# or
pipx install git+https://github.com/letwir/trackfs/
pipx inject trackfs psutil

# trackfs-plan 単体のインストール (Rust CLI / ネイティブ FUSE ヘルパー)
cargo install --git https://github.com/letwir/trackfs.git --branch dev-rust --locked trackfs-plan
```
でインストールできます。

参考:  
https://serhii.net/dtb/250121-0951-pipx-inject-library-into-app-environment/  
https://note.com/rily_cat/n/neefa6067afaa  
-----

### サービス化の例(venv使用)


```bash
# フォルダパス
## 実ファイルのある場所
SRC=/mnt/NAS/Music/
## FUSEフォルダ
OUT=/mnt/music/
## サイズインデックス用ディレクトリ (ソース・マウント先外の 0700 専用ディレクトリ)
INDEX_DIR=/var/lib/trackfs
# allow_other を使うため /etc/fuse.conf に user_allow_other を有効化
grep -qxF 'user_allow_other' /etc/fuse.conf || echo 'user_allow_other' | sudo tee -a /etc/fuse.conf
# インデックス用ディレクトリ作成
sudo install -d -m 0700 "$INDEX_DIR"
# venv環境構築
sudo mkdir -p /opt/trackfs
sudo python -m venv /opt/trackfs/venv
# systemd登録
sudo tee /etc/systemd/system/trackfs.service <<EOF
[Unit]
Description=trackfs service
After=network-online.target

[Service]
Type=simple
ExecStart=/opt/trackfs/venv/bin/python /opt/trackfs/venv/bin/trackfs --root-allowed --index-db /var/lib/trackfs/index.sqlite3 --reuse-frames -t 25 $SRC $OUT
User=root
Group=root
SyslogIdentifier=trackfs
Restart=on-failure
RemainAfterExit=no
RestartSec=100ms
StandardOutput=journal
StandardError=journal

[Install]
WantedBy=multi-user.target
EOF
sudo install -D -m 0644 systemd/trackfs.service.d/limits.conf \
  /etc/systemd/system/trackfs.service.d/limits.conf
sudo systemctl daemon-reload
sudo systemctl enable trackfs.service
sudo systemctl restart trackfs.service
```

`--index-db` にはソースやマウント先の外にある `0700` パーミッションのローカル専用ディレクトリを指定してください。非 root ユーザーで実行する場合も `/etc/fuse.conf` に `user_allow_other` が必要です。

`trackfs` はアクティブな FUSE ファイルハンドルごとにファイル記述子を保持します。
既定の soft limit（1024）で `EMFILE` にならないよう、同梱の drop-in は soft
limit を 65,536、hard limit を 524,288 に設定します。



=======  
`trackfs` is a read-only FUSE filesystem that splits audio files that contain full albums into individual FLAC files per track.

`trackfs` supports three flavors of album files:
* FLAC files with embedded cuesheets (FLAC+CUE)
* FLAC files with accompanying cuesheet
* WAVE files with accompanying cuesheet

Accompanying cuesheets must use the fileextension `.cue` and have the same basename as album file.

The recommended way to use `trackfs` is using the docker image `andresch/trackfs`. In case you want to use `trackfs` without docker see section [Manual Installation](https://github.com/andresch/trackfs#manual-installation) below.
 
Usage
-----

You can directly run `trackfs` on any Linux system with Docker and FUSE installed.

### Getting started

The simplest way to get familiar with `trackfs` is to just launch it from the command-line:

```
docker run --rm \
    --name=trackfs \
    --device /dev/fuse \
    --cap-add SYS_ADMIN \
    --security-opt apparmor:unconfined \
    -v /path/to/yourmusiclibrary:/src:ro \
    -v /path/to/yourmountpoint:/dst:rshared \
    andresch/trackfs \
    --root-allowed
```

Replace `/path/to/yourmusiclibrary` with the root directory where `trackfs` scans for your album files and `/path/to/yourmountpoint` with the directory that you want to use as mount point for the `trackfs`-filesystem. Ideally the mount point already exists, if not, docker will create the directory (but then with root as owner)

Once started you will find all directories and files from your music library also in the `trackfs`-filesystem. Only album files got replaced: Instead of a single album file you will find individual FLAC files for each track found in the cue sheet. The track-files will have the following names:

    {album-file}.#-#.{tracknumber}.{track-title}.flac

Dots in track titles are preserved. If a title contains the reserved track
separator (`.#-#.` by default), one of its characters is replaced in the filename
to keep the source album and track number unambiguous. For example,
`mix.flac.#-#.002` becomes `mix.flac._-_.002` in the filename. This affects only
the virtual filename, not the title stored in the track's tags. The same rule
applies to custom separators; a separator consisting only of dots requires dots
in the title to be replaced as well.

While the tracks can be used like regular files, they don't exist in the physical file system on your machine. Instead `trackfs` creates them on the fly whenever an application starts loading any of the track files. This usually takes (depending on your system) a few seconds.

Virtual track sizes are exact. The first `stat`/metadata request may therefore
extract the track before it is opened; the generated file is cached for the
normal temporary-file TTL. This costs more work during a cold metadata scan,
but avoids truncated reads and incorrect range responses caused by estimates.

#### Docker arguments

In case you're not familiar with docker, a quick explanation on the used docker arguments:

* `-v /path/to/yourmusiclibrary:/src:ro`: make your music library accessible for trackfs by mounting it to /src in read-only mode inside your docker container
* `-v /path/to/yourmountpoint:/dst:rshared`: share the trackfs filesystem (`/dst` inside the container) accessible under your mount point
* `andresch/trackfs`: the name of the `trackfs` docker image on docker hub.
* `--device`, `--cap-add` `--security-opt`: With those arguments you grant the docker container the privileges required to mount FUSE filesystems. You can try to leave out the `--security-opt` option as it is not required on all systems. There is [onging discussion](https://github.com/docker/for-linux/issues/321) if docker containers should allow mounting FUSE filesystems, by just using the `--device` option, but for now this is not the case.
* `--rm`: remove the orphaned container after termination

Please refer to the [docker run documentation](https://docs.docker.com/engine/reference/commandline/run/) for more details.

### Running `trackfs` as regular user 

While the above is working just fine, it is not the recommended way to use `trackfs` as it runs `trackfs` inside the docker container as user root. Running as root does allow `trackfs` to access any file in your music library, irrespective of its underlying file permissions. If we would have omitted the `--root-allowed` argument, `trackfs` would have terminated with a corresponding error message.

Instead it is recommended to let `trackfs` run as a regular user. For that to work we need a few changes:
- Make sure that in your host system the file `/etc/fuse.conf` has the option `user_allow_other` enabled, e.g. by calling from your command line 
  ```sudo echo "user_allow_other" >> /etc/fuse.conf```
- Make sure that your mount point already exists and is owned by the user that is supposed to run `trackfs`.
- Use the docker run option `--user` to define the user that will run `trackfs` 

  E.g. the following docker command would run `trackfs` with the current user:

  ```
  docker run --rm \
    --name=trackfs \
    --device /dev/fuse \
    --cap-add SYS_ADMIN \
    --security-opt apparmor:unconfined \
    --user $(id -u):$(id -g) \
    -v /path/to/yourmusiclibrary:/src:ro \
    -v /path/to/yourmountpoint:/dst:rshared \
    andresch/trackfs 
  ```

### All `trackfs` options

`trackfs` provides a few options that allow you to tweak its default behavior: 

* `-e EXTENSION`, `--extension EXTENSION` (default: "(\\.flac|\\.wav)") : 
  A regular expression matching file extension of album files in the music library 
* `-s SEPARATOR`, `--separator SEPARATOR` (default: ".#-#."): 
  The separator used inside the name of the track-files. Must never occur in regular filenames 
* `-i IGNORE`, `--ignore-tags IGNORE` (default: "CUE_TRACK.*|COMMENT"):
  A regular expression matching all tags in the FLAC+CUE file that will not be copied over to the track FLACs 
* `-k`, `--keep-album`: 
  Keep the source album file (FLAC+CUE or WAVE) in the `trackfs` filesystem in addition to the individual tracks
* `-t TITLE_LENGTH`, `--title-length TITLE_LENGTH` (default: 20):
  Nr. of characters of the track title in filename of track 
* `--root-allowed`:
  Allow running `trackfs` as with root permissions; Neither necessary nor recommended. 
  Use only when you know what you are doing
* `-v`, `--verbose`:
  Activate info-level logging
* `-d`, `--debug`:
  Activate debug-level logging
* `--backend {auto,rust,python}` (default: `auto`):
  Select the FUSE backend. On Linux, `auto` uses the native Rust helper (`trackfs-plan mount`) when installed and falls back to Python otherwise; `rust` requires `trackfs-plan`; `python` forces the legacy Python FUSE backend
* `--index-db DB`:
  Opt-in persistent SQLite WAL exact-size index (for example `/var/lib/trackfs/index.sqlite3`) stored in a trusted local private (`0700`) directory outside both the source and mount trees
* `--reuse-frames`:
  Opt-in pure-Rust FLAC frame reuse without spawning external `flac` decode subprocesses (automatically falls back for WAVE, 8-bit audio, or cuts shorter than 16 samples)


You can use `-h`, `--help` to get a list of all options. The image defaults to
`-t 256 /src /dst`. Supplying command arguments replaces these defaults, so include
the source and mount paths when overriding options, for example:

```sh
docker run --rm --device /dev/fuse --cap-add SYS_ADMIN \
    --security-opt apparmor:unconfined \
    -v /path/to/music:/src:ro -v /path/to/mount:/dst:rshared \
    trackfs:local --root-allowed -t 40 /src /dst
```

Meta-Data in in Track Files
---------------------------

Most tags of the album file will be set in the track files too. There are only two exceptions:
* Tags that contain multi-line values (like the `CUESHEET`-tag)
* Any tag whose name matches the regular expression of the `--ignore-tags` option (default: `"CUE_TRACK.*|COMMENT"`)

In addition `trackfs` does the following modifications to tags:
- If the album file contains an `ARTIST` tag but no `ALBUMARTIST` tag, then an `ALBUMARTIST` tag will be created with the value of `ARTIST` tag.
- If the album file contains a `TITLE`tag, but no `ALBUM` tag, then an `ALBUM` tag will be created with the value of the `TITLE` tag.
- If the cue sheet contains a `TITLE` tag for a given track, it overwrites the `TITLE` tag from the album file
- If the cue sheet contains a `PERFORMER` tag for a given track, it overwrites the `ARTIST` tag from the album file
- If the cue sheet contains a `SONGWRITER` tag for a given track, it overwrites the `COMPOSER` tag from the album file
- Any other information from the cue sheet will only be used to add their missing corresponding tags from the audio file, but never to overwrite an existing tag. 

Cue sheet entries of type `PERFORMER`, `SONGWRITER` will be split at ";" characters and create multiple tags in the track file.

In case the album has embedded pictures, the first picture will be available in the track file. Alternatively `trackfs` will scan the directory for a jpg-file with the same basename as the album file or a file named `folder.jpg`

Manual Installation
-------------------

In case you want/have to run `trackfs` on some linux system without docker you can also install the python package `trackfs` manually. Please refer to the [homepage of the trackfs python package](https://pypi.org/project/trackfs/) for further information.

To install the `dev-rust` branch directly from GitHub (requires a Rust toolchain to compile `trackfs-plan`, plus `fuse3` / `fusermount3` at runtime for the native Rust FUSE backend):

```sh
pip install git+https://github.com/letwir/trackfs.git@dev-rust
```

Or install the standalone `trackfs-plan` binary directly with Cargo:

```sh
cargo install --git https://github.com/letwir/trackfs.git --branch dev-rust --locked trackfs-plan
```

### Rust native FUSE architecture (`dev-rust`)

* **Rust native FUSE backend (`--backend auto|rust|python`)**: On Linux, the default `auto` mode dispatches to `trackfs-plan mount` using `fuser` (`/dev/fuse` + `fusermount3`, no `libfuse-dev` compile-time headers required). Supported FLAC tracks are served on demand via `read_at()` with zero temporary files, kernel cache invalidation via `notify_inval_inode`, a 128 MiB track cache budget, and Unicode plus Shift-JIS / EUC-JP / ISO-2022-JP CUE sheet decoding. Passing `--backend python` retains the legacy `fusepy` (`libfuse.so.2`) backend.
* **Persistent SQLite WAL size index (`--index-db`)**: Caches exact virtual track sizes in a local SQLite WAL database (e.g. `--index-db /var/lib/trackfs/index.sqlite3`) located in a private `0700` directory outside both the source library and the mount point.
* **Pure-Rust FLAC frame reuse (`--reuse-frames`)**: Splices FLAC frames in pure Rust with zero external `flac` decode subprocesses, automatically falling back when handling WAVE inputs, 8-bit audio, or cuts shorter than 16 samples.
* **Host FUSE configuration**: Enable `user_allow_other` in `/etc/fuse.conf` when mounting with `allow_other` (for example under `systemd` or non-root users).

Building this checkout and development
--------------------------------------

The runtime and development images use Python 3.13 and FLAC 1.5.0. The Python
package retains compatibility with Python 3.8 and newer. Package metadata lives
in `pyproject.toml`, and `VERSION` is the single source of the package version.

Build the current checkout (no installation from a third-party Git branch):

```sh
docker build -t trackfs:local .
docker run --rm trackfs:local --help
```

The Compose configuration builds that same checkout. Set explicit IDs and paths
before starting it:

```sh
export TRACKFS_UID="$(id -u)"
export TRACKFS_GID="$(id -g)"
export SRC_PATH=/absolute/path/to/music
export DST_PATH=/absolute/path/to/mount
docker compose config
docker compose up --build -d
```

The runtime image uses separate FLAC/application build stages and copies only
runtime binaries and an installed virtual environment; build tools are excluded.

For absolute symlinks whose targets need their original host paths inside the
container, optionally mount a **narrow library parent** read-only:

```sh
export SRC_ROOT=/absolute/path/to/library-parent
docker compose -f docker-compose.yml -f docker-compose.symlinks.yml config
docker compose -f docker-compose.yml -f docker-compose.symlinks.yml up --build -d
```

Do not set `SRC_ROOT` to `/` or expose unrelated host directories. This override
is opt-in and does not change the default source/mount bindings. A symlinked
source root is supported; absolute links within either its lexical or canonical
root are translated to relative links inside the FUSE mount. External and
already-relative link targets are preserved, as are directory symlinks below
the mounted root.

Prefer a non-root UID/GID with read access to the source and write access to the
mount directory. If deliberately running as root, explicitly override the
service command to include `--root-allowed` as well as `/src /dst`.

For development, open the repository in its Dev Container, or build
`docker build -f Dockerfile.dev -t trackfs:dev .` and bind-mount the checkout at
`/work`. The launcher installs `.[dev]` into `/work/.venv` without clearing an
existing environment. The developer commands in `tools.sh` use this workspace.

Idle extracted tracks normally remain cached for at least 60 seconds and twice
their track duration, whichever is longer. To keep large metadata scans from
filling a tmpfs-backed temporary directory, the published track cache has a
1 GiB budget: least-recently-used idle files can be removed before their TTL
when that budget is exceeded. Active references are never evicted, so active
tracks and in-progress converter scratch files can temporarily exceed the budget.
One lazy cleanup thread services the whole cache and exits when it drains.
Preloading starts halfway through a track; speculative checks are coalesced per
path and limited to 64 queued/running checks. Failed/stale releases do not
underflow reference counts. Metadata scans still incur extraction costs.

When sharing a host FUSE mount with an LXC/container, a host-side TrackFS restart
can leave an existing bind mount attached to the disconnected old filesystem.
Stop consuming containers before restarting TrackFS, verify that the host mount
is ready, and then start the containers so they bind the new mount. A
`Transport endpoint is not connected` error inside a container while the host
path works is a sign of this problem; compare the mount device IDs with
`findmnt -T <path> -o TARGET,MAJ:MIN,FSTYPE` in both namespaces. Restart the
consumer container if needed; a shared bind mount alone does not guarantee that
replacing the host FUSE mount updates an already-running consumer.

The validation workflow tests Python 3.8/3.13, builds an sdist and a wheel from
it, tests both installed CLI entrypoints, and builds/smoke-tests both Docker
images. Temporary FUSE tests run against both runtime and development images,
including FLAC/WAVE integrity and a symlinked source root. No production music library or mount is used by these checks.
To run that opt-in smoke test locally with FLAC 1.5.0 and FUSE permissions:

```sh
TRACKFS_FUSE_SMOKE=1 python -m unittest discover -s tests -v
```

Status
------

`trackfs` is currently in an early stage. While it runs stable on the author's NAS, it has not been tested in other environments, esp. on various Linux distributions with different kernels/FUSE versions. Using the dockerized version should remove some of the difficulties, but given the dependencies on FUSE, some my still remain. 

Also keep in mind that this is the author's first python project, so don't expect that the source code matches professional quality criteria of experienced python coders.

### Future improvements:

There are a few ideas for additional improvements
* Find out if there is a way to extract tracks from the FLAC+CUE file without re-encoding the track. This should allow to increase the performance when starting to read a track massively
* ~~Allow encoding in other audio-formats (esp. mp3). While you can create a FUSE chain, by using mp3fs with the trackfs filesystem as source, the performance of that approach is not very compelling and a unified solution might provide bette results.~~ ([ffmpegfs](https://github.com/nschlia/ffmpegfs/tree/VERSION_2.3) has picked up the idea of cuesheets for splitting and transcoding; currently only in dev branch, but soon on master. No need to reinvent the wheel) 

Troubleshooting
---------------

When `trackfs` doesn't get properly terminated, then your system might still have an orphaned mount point. When you then restart `trackfs` this will fail with a corresponding error message.

In that case you have to first unmount the orphaned mount point by calling:

```
sudo umount /path/to/yourmountpoint
```
   
In case the path to your mountpoint contains a symbolic link the above might not work as `umount` expects the _real_ path of the mount point. In that case use

```
mount -t fuse
```

to find the path that `umount` expects.

In case `trackfs` hangs (should not happen, but just in case) you might have to explicitly kill it. For that we use the `docker stop` command (which give the container a chance to currently shutdown before killing it). This requires the container name or container id as parameter.

If you have defined a container name (e.g. to "trackfs") you can just use

```
docker stop trackfs
```

otherwise your first have to find the id of the container that runs the andresch/trackfs image:

```
docker stop $(docker ps | awk '/andresch\/trackfs/{print $1}')
```
	
Acknowledgments
---------------

`trackfs` began its live as a clone of [FLACCue](https://github.com/acenko/FLACCue). While FLACCue is designed for the usage with the Plex media server, the underlying idea of both projects is the same. Although there is little unmodified code of FLACCue left in `trackfs`, the project would most likely not have been started without the ideas in this groundwork. Kudos go to [acenkos](https://github.com/acenko)!

License
-------

`trackfs` is licensed under the terms of the [GNU Lesser General Public License v3.0](https://github.com/andresch/trackfs/blob/master/LICENSE.md)

