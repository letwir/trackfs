@meta=text/POLYGLYPH×SIGMA/1
@codec=nearest_ancestor(POLYGLYPH.md);read_before_body=true
@authority=SIGMA/1+routed-LRF-only;PG=representation-only
@decode_failure=STOP;unknown=preserve;action=blocked;ask=true

# trackfs · LLM semantic map

§0 SCOPE
Doc=repo説明≠agent-policy≠操作許可; PG=意味圧縮, ¬逐語復元.
Codec=./POLYGLYPH.md; human=./README.md; facts→実装優先.
Basis=code@2e03ea6(dev-rust); VERSION=0.2.8; 将来値→VERSION/Cargo.toml/pyproject.toml/source再照合.
Fork=letwir/trackfs←andresch/trackfs; Linux FUSE RO filesystem; license→LICENSE.md(LGPL-3.0-or-later / LGPLv3+).
Intent=1album/1audio+CUE→per-track virtual FLAC→Navidrome/Emby等の通常ファイル読取.
¬永続split library; zero-copy(Rust VirtualFlacPlan)=supported FLACで`/tmp`書込0; WAVE/非対応FLAC/Python経路はbounded temp使用.

§1 FLOW + MAP
CLI `trackfs`=`trackfs:main`; `python -m trackfs`→`trackfs/__main__.py`→`__init__.py:main`.
`trackfs/__init__.py`: thin launcher (`--backend {auto,rust,python}`, `--index-db`, `--reuse-frames`);
  `auto`=Linux∧`trackfs-plan`有→Rust `trackfs-plan mount`, else Python `TrackFSOps` (`attr_timeout=0` iff `--index-db`∨`--reuse-frames`).
Rust crate (`Cargo.toml`: `trackfs-plan 0.2.8`, `setuptools-rust`経由build):
  `src/main.rs`: CLI dispatch (`trackfs-plan` 75Hz boundary planner, `index-init`, `index-put`, `splice`, `mount` / `MountConfig`).
  `src/index.rs`: private local SQLite WAL measured-size index (`rusqlite 0.32.1` bundled, `0600` regular file/`nlink==1`, `WITHOUT ROWID`, `APPLICATION_ID=TRFS`, `trusted_schema=OFF`, `synchronous=FULL`, 250ms `BUSY_TIMEOUT`, concurrent `index-init` idempotent).
  `src/splice.rs` + `src/splice/{format,decode,tests}.rs`: pure-Rust RFC 9639 FLAC boundary decoder & interior frame reuse (zero external `flac` subprocesses; fixed-block 16/24-bit mono/stereo; exit `3` fallback for 8-bit/variable-block/>2ch/<16-sample cuts).
  `src/virtual_flac.rs`: zero-copy on-demand `VirtualFlacPlan::read_at()` (metadata prefix + verbatim boundary frames + interior `pread` pointers, zero `/tmp` writes for supported FLAC, JPEG/PNG picture wrapping).
  `src/cue.rs`: pure-Rust CUE parser (UTF-8/UTF-16/Shift-JIS/EUC-JP/ISO-2022-JP/Windows-1252 via `encoding_rs`), exact Vorbis/CUE tag merge, `freshness_signature`.
  `src/naming.rs`: `NamingConfig` NFC filename sanitization, reverse path parsing, symlink target rewriting.
  `src/fuse_fs.rs`: `fuser 0.14` pure-Rust `/dev/fuse` + `fusermount3` (`abi-7-12`, zero `libfuse-dev` build headers), `notify_inval_inode`, generation-bound `open`/`read` (`SourceIdentity`), 128 MiB / 256-entry track cache, sidecar-aware virtual `mtime`, non-sticky transient I/O errors, 120s bounded WAVE/fallback `flac` encode.
Python modules (`trackfs/`):
  `trackfs/sizeindex.py`: `SizeIndex` per-thread RO SQLite reuse, `validate_index_path`, `resolve_helper`, `digest`.
  `trackfs/albuminfo.py`: Mutagen + `cuesheet` parser, `freshness_signature` + `lru_cache(maxsize=256)` (`_get`).
  `trackfs/cuesheet.py`: Lark grammar→`CueSheet`/`Track`/`Time` (CD frame=1/75s).
  `trackfs/fusepath.py`: `Factory`↔`FusePath`, `readdir` album→track展開.
  `trackfs/flactracks.py`: legacy Python `TrackManager` (1 GiB LRU/TTL cache, `MAX_PRELOAD_CHECKS=64`, `index_db`/`reuse_frames`対応).
  `trackfs/fuseops.py`: legacy Python `TrackFSOps` (`OpenFileInfo` + `source_stat`, `EROFS` on write).
Build/Deploy: `Cargo.toml`+`Cargo.lock`+`pyproject.toml`+`VERSION`+`setup.py`; `Dockerfile`+`docker/build-flac.sh`+`launcher.sh`; `Dockerfile.dev`+`dev-launcher.sh`+`tools.sh`.

§2 INPUT → NAMESPACE → TAGS
入力∈{FLAC+embedded CUESHEET tag, FLAC+external CUE, WAVE+external CUE}.
外部候補={audio-path, audio-stem}×{.cue,.CUE}; CUE無し→通常ファイル公開.
既定album拡張regex=`(?i:\.flac|\.wav)`; source通常files/dirsも公開; `-k`無し時は元album隠蔽.
曲名例=`album.flac.#-#.001.Title.flac`; index=3桁; separator=`.#-#.`; output=`.flac`.
Unicode→NFC; title既定上限20文字; filename危険文字→`_`; title内separator構成文字置換(all-dot例外あり); sanitization≠metadata title変更.
Tags=album→CUE album補完→track上書き; `CUESHEET`∧`--ignore-tags`(既定`CUE_TRACK.*`)除外;
  `ALBUMARTIST`←`ARTIST`, `ALBUM`←`TITLE`(欠損時のみ); `TRACKTOTAL`←曲数.
  `ARTIST->COMPOSER`合成なし (`COMPOSER`は明示tag/CUE `SONGWRITER`のみ); `REPLAYGAIN_TRACK_*`はalbum由来を除外しtrack固有のみ保持.
Art=embedded `PICTURE`優先→`album-stem.jpg`/`folder.jpg` fallback (JPEG/PNG wrapping対応).
Symlink=通常link保持; source root内absolute target→mount内relative; 外部target/relativeは保持.

§3 CONVERSION + CONCURRENCY + BOUNDS
Rust native (`src/fuse_fs.rs` + `src/virtual_flac.rs`):
  Supported FLAC (fixed-block 16/24-bit mono/stereo, ≥16-sample cut)→`VirtualFlacPlan::read_at()` zero-copy `pread` (zero `/tmp` files).
  WAVE / unsupported FLAC→120s bounded (`FALLBACK_ENCODE_TIMEOUT`) `flac` subprocess encode→bounded temp cache (`MAX_CACHED_TEMP_FILES=64`).
  Track cache=`TRACK_CACHE_CAPACITY=256`, `MAX_TRACK_CACHE_BYTES=128 MiB`; `ALBUM_CACHE_CAPACITY=256`.
  Freshness & consistency: sidecar-aware virtual `mtime`; `freshness_signature`変化時 `notify_inval_inode` (`INVAL_QUEUE_CAPACITY=256`);
  `open`/`read`は`SourceIdentity` (size/mtime_ns等) generation-bound検証; transient I/O errorはnon-sticky (cache汚染しない).
  `--index-db`: SQLite WAL (`0600`, source/mount外) へ実測size記録・再利用.
Python legacy (`trackfs/flactracks.py`):
  `TrackManager`: `RLock`+`Condition`待機; `DEFAULT_CACHE_MAX_BYTES=1 GiB`; `TTL=max(60s, 2×duration)`;
  Preload=`ThreadPoolExecutor(2)`, `MAX_PRELOAD_CHECKS=64`; active (`ref_count>0`) 保護; lazy cleanup daemon.

§4 RUN + DEPLOY
Runtime=Linux (native Rust `fuser 0.14` `/dev/fuse` + `fusermount3` for `AutoUnmount`; zero `libfuse-dev` build headers) + Python≥3.8 (`mutagen`, `fusepy`, `Lark`, `chardet`, `psutil` for launcher/Python fallback); external `flac`/`metaflac` for WAVE/fallback.
CLI=`trackfs [options] SOURCE MOUNT`; flags:
  `-s/--separator`; `-e/--extension`; `-i/--ignore-tags` (default `CUE_TRACK.*`);
  `-k/--keep-album`; `-t/--title-length` (default `20`); `--root-allowed`;
  `--index-db DB`; `--reuse-frames`; `--backend {auto,rust,python}`; `-v/--verbose`; `-d/--debug`.
  (`trackfs-plan mount` also supports `--no-allow-other`).
Docker (`Dockerfile`): multi-stage (`flac-builder` FLAC 1.5.0 + `app-builder` `cargo`/`rust` + `runtime` Alpine with `fuse`/`libogg`/`libstdc++`; runtime環境でnative `AutoUnmount`使用時は`fuse3`+`fuse`構成を確認).
Compose: `TRACKFS_UID`, `TRACKFS_GID`, `SRC_PATH`, `DST_PATH`; source RO, dst `rshared`, `/dev/fuse`, `SYS_ADMIN`, `apparmor:unconfined`, `network_mode:none`.
systemd: `LimitNOFILE=65536:524288`. Container/LXC bind共有時: consumer停止→TrackFS再起動→mount確認→consumer起動.

§5 VALIDATE + CHANGE GUIDE
Rust tests (`cargo test --locked`): `src/splice/tests.rs`, `src/cue.rs`, `src/naming.rs`, `src/index.rs`, `src/virtual_flac.rs`, `src/fuse_fs.rs`, `src/main.rs`.
Python tests:
  `test_sizeindex.py` (RO SQLite/path validation/freshness/failure paths),
  `test_flac_precision.py` (sample-exact cuts, metadata/tag merge, `COMPOSER`/`REPLAYGAIN_TRACK_*`),
  `test_fuse_smoke.py` (opt-in `TRACKFS_FUSE_SMOKE=1`: Rust+Python backends, FLAC/WAVE/links),
  `test_{regressions,title_lookup,pr3_integration,pr3_latest,preload_lifecycle,track_scheduling,cache_budget}.py`.

```sh
cargo test --locked
python -m unittest discover -s tests -v
# FUSE mount権限 + flac/metaflac + fusermount(3)が必要; production mountは不使用
TRACKFS_FUSE_SMOKE=1 python -W error::ResourceWarning -m unittest discover -s tests -v
```

CI=.github/workflows/validate.yml: Python 3.8/3.13 tests→sdist/wheel→installed CLI→Compose config→Docker build+smoke.
Invariant=RO source∧正確size∧SourceIdentity generation整合∧non-sticky transient error∧bounded cache/encode∧no host-specific paths/LXC IDs/credentials/ephemeral measurements.
この文書は設計map; 変更時は実装/`README.md`/`POLYGLYPH.md`と相互照合.
