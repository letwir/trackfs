@meta=text/POLYGLYPH×SIGMA/1
@codec=nearest_ancestor(POLYGLYPH.md);read_before_body=true
@authority=SIGMA/1+routed-LRF-only;PG=representation-only
@decode_failure=STOP;unknown=preserve;action=blocked;ask=true

# trackfs · LLM semantic map

§0 SCOPE
Doc=repo説明≠agent-policy≠操作許可; PG=意味圧縮, ¬逐語復元.
Codec=./POLYGLYPH.md; human=./README.md; facts→実装優先.
Basis=code@930941a; VERSION=0.2.8(snapshot); 将来値→VERSION/pyproject.toml/source再照合.
Fork=letwir/trackfs←andresch/trackfs; Linux FUSE RO filesystem; license→LICENSE.md(package classifier=LGPLv3+).
Intent=1album/1audio+CUE→per-track virtual FLAC→Navidrome/Emby等の通常ファイル読取.
¬永続split library; ¬zero-temp-space: mount上は仮想, 実変換出力はtemp領域を消費.

§1 FLOW + MAP
CLI trackfs=trackfs:main; python -m trackfs→trackfs/__main__.py→__init__.py.main.
main→argparse→TrackFSOps→fusepy.FUSE(foreground,allow_other).
trackfs/fuseops.py: TrackFSOps=dispatch/root mapping/getattr/open/read/release/readdir/readlink/statfs;
  fh→OpenFileInfo(position,RLock); read=同一fh直列化; RO違反flags→EROFS;
  open失敗→参照返却; release→参照返却∧fd close.
trackfs/fusepath.py: Factory↔FusePath; vpath↔source+track-num; readdir→albumを曲一覧へ置換.
trackfs/albuminfo.py: Mutagen metadata+embedded/external CUE; cached_property; get=LRU(5);
  chardet→外部CUE decode; 不明encoding/parse失敗→警告∧CUE無視; 非audio→ValueError.
trackfs/cuesheet.py: Lark grammar→CueSheet/Track/Time; CD frame=1/75秒; 整数Time=秒.
trackfs/flactracks.py: TrackManager=registry/変換/参照/先読み/temp回収.
pyproject.toml=package/deps/entrypoint; VERSION=版の単一源; setup.py=compat shim.
Dockerfile+docker/build-flac.sh=runtime build; launcher.sh=UID passwd entry∧exec;
Dockerfile.dev+.devcontainer/+dev-launcher.sh+tools.sh=開発補助.

§2 INPUT → NAMESPACE → TAGS
入力∈{FLAC+embedded CUESHEET tag,FLAC+external CUE,WAVE+external CUE}.
外部候補={audio-path,audio-stem}×{.cue,.CUE}; CUE無し→通常ファイルとして公開;
  unsupported/corrupt audio→ValueError可, silent fallback保証なし.
既定album拡張regex=(?i:\.flac|\.wav); sourceの通常files/dirsも公開.
曲名例=album.flac.#-#.001.Title.flac; index=3桁; separator=.#-#.; output=.flac.
Unicode→NFC; title既定上限20文字; filename危険文字→_; 通常dot保持.
title内separator→構成文字の置換でsource/track誤認防止; custom separatorにも適用;
  all-dot separator例外→title dotも置換. filename sanitization≠metadata title変更.
既定album隠蔽; -k→元albumも表示.
Tags=album→CUE album補完→track上書き; multiline/ignore-regex除外;
  ALBUMARTIST←ARTIST, ALBUM←TITLE (欠損時のみ);
  TRACKTOTAL←曲数, COMPOSER←ARTIST (欠損∧ARTIST有り時).
Art=embedded picture優先→album-stem.jpg/folder.jpg fallback;
  FLAC1.5 embedded画像→明示MIME+dimensions, temp拡張子推測に依存しない.
Symlink=通常link保持; root link→mount rootはdirectory;
  source root内absolute target→mount内relative; 外部target/relative linkは保持;
  external targetの到達性は環境依存, 自動host公開なし.

§3 CONVERSION + CONCURRENCY + BOUNDS
FLAC=metaflac画像抽出; flac decode(skip/until) PIPE→flac encode(level0,CPU並列).
WAVE=必要framesを中間WAVEへchunk copy→flac encode.
subprocess=argv配列∧¬shell; decoder/encoder双方の失敗を検出;
  output失敗∧画像/中間scratch→cleanup. tags quotingはargv生成との互換維持.
registry key=virtual path; state∈{absent,announced(None),available(TrackInfo)}.
TrackInfo={temp_file_path,ref_count,last_accessed,duration,size_bytes}; RLock保護;
  Condition→同一曲の重複変換待機; 成功/失敗通知; ¬0.5秒polling.
getattr.st_size=実生成FLACの正確なbytes; cold statでも変換し得る;
  stat中は一時参照保持; 推定sizeへの変更⇒truncated read/range誤応答risk.
TTL=max(60秒,2×duration); idle=LRU eviction対象, active(ref_count>0)は保護.
Cache budget=1GiB(manager既定); 超過⇒idle LRUをTTL前でも削除;
  active出力∪変換中scratchは一時超過可; ¬process/cgroup全メモリ上限.
_cleanup=cache全体1 lazy daemon; 空なら終了; unlink+registry更新は参照取得とatomic;
  unlink失敗→entry保持∧再試行. stale/failed release→参照underflow防止.
Preload=連続readでoffsetから残り時間概算→既定half-duration時点;
  ThreadPoolExecutor(2); path毎check集約; queued+running checks≤64;
  acquired-referenceだけpublish; origin close中の抽出完了→next参照返却;
  job失敗/submit失敗→reservation解除. ¬active変換数全体のhard cap.
Limits≠CLI options: cache/queue値変更→TrackManagerと回帰testsを照合.

§4 RUN + DEPLOY
Runtime=Python≥3.8; deps={mutagen,fusepy,Lark,chardet,psutil};
  native={FUSE/libfuse,flac,metaflac}; Docker=Python3.13-Alpine+FLAC1.5.0.
CLI syntax=trackfs [options] SOURCE MOUNT; flags:
  -s/--separator; -e/--extension(regex); -i/--ignore-tags(default CUE_TRACK.*|COMMENT);
  -k/--keep-album; -t/--title-length; --root-allowed; -v/--verbose; -d/--debug.
root既定拒否; 非root推奨(read source/write mount); allow_other→FUSE設定確認.
Docker=multi-stage: FLAC build+app venv→runtime; compiler/git/docs build tools非同梱;
  CMD=-t 256 /src /dst; args指定⇒CMD全置換, source/mountも指定.
Compose=local checkout build; env必須={TRACKFS_UID,TRACKFS_GID,SRC_PATH,DST_PATH};
  source RO, destination rshared, /dev/fuse, SYS_ADMIN, apparmor:unconfined, network_mode:none.
  symlinks override→SRC_ROOTを狭いlibrary親としてRO同経路bind; ¬host /公開.
systemd/trackfs.service.d/limits.conf→LimitNOFILE=65536:524288;
  理由=active FUSE handle毎fd保持; mount依存/UID/GIDは導入先で設定.
Container/LXC bind共有時: consumer停止→host TrackFS再起動→mount正常確認→consumer起動;
  hostだけ再mount⇒旧FUSE bind残存可; ENOTCONNなら両namespaceのfindmnt MAJ:MIN比較;
  shared設定単独≠再mount追従保証. 運用変更/再起動は別途許可と影響確認.
Observe={RSS,threads,FD,encoder children,tmp容量,cgroup anon/file/shmem/inactive_file,scan進捗/errors};
  fileにはtmpfs含む; inactive_file多量≠Python leak; reclaim実証なしで安全断定しない.
  watcher巡回≠正式scan; scan開始/進捗/完了ログとskip/errorを照合.

§5 VALIDATE + CHANGE GUIDE
Tests=unittest; tests/test_{regressions,title_lookup,pr3_integration,pr3_latest}.py→
  Time/metadata/Unicode/曖昧title/symlink/RO/exact-size/converter failure;
  test_preload_lifecycle.py→close/prepare race;
  test_track_scheduling.py→Condition成功/失敗wake,check集約/上限/reservation回収;
  test_cache_budget.py→LRU/active保護/300 releases/単一worker/expiry/unlink retry;
  test_fuse_smoke.py→一時library/mountでFLAC/WAVE/links/整合性; opt-in.

```sh
python -m pip install .
python -m unittest discover -s tests -v
# FUSE mount権限 + flac/metaflac + fusermount(3)が必要; production mountは不使用
TRACKFS_FUSE_SMOKE=1 python -m unittest discover -s tests -v
python -m pip install build
python -m build
```

CI=.github/workflows/validate.yml (pull_request/workflow_dispatch):
  Python3.8/3.13 tests→sdist/wheel→checkout外installed CLI;
  Compose config→runtime/dev Docker build→temporary FUSE smoke;
  push単独≠このvalidation実行済み保証. release automation→同directory他workflow参照.
変更入口: naming→fusepath+title tests; tags/CUE→albuminfo/cuesheet+metadata tests;
  latency/cache/race→flactracks+scheduling/cache/preload tests;
  filesystem/handle→fuseops+RO/symlink/smoke tests; image→Dockerfiles/launchers/Compose+CI.
Invariant=RO source∧正確size∧参照均衡∧active保護∧bounded idle/queue∧source一意mapping;
  ¬既存tags/Unicodeを圧縮文だけで推測変更; 実装/人間README/codecは更新時相互照合.
この文書は設計map; host固有path/LXC ID/認証情報/一時監視値/完走主張を永続仕様にしない.
