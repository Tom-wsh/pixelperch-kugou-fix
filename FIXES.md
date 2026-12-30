# Fixed build of PixelPerch 1.4.2 — KuGou lyrics

> 本仓库为 [Rover1218/PixelPerch](https://github.com/Rover1218/PixelPerch) v1.4.2 的**修复版 fork**，遵循 MIT（保留原 `LICENSE` 与版权声明）。上游功能全部保留，改动集中在音乐歌词链路，用于在 Windows 上配合**酷狗音乐**的歌词显示。
> **状态：已知问题已修复**（2026-12-30 验证并部署）。

## 已知问题 → 修复结果

| 已知问题 | 根因 | 修复 |
| --- | --- | --- |
| 开启歌词后一直显示「未找到」 | 歌名带有括号后缀、译名、多歌手，查询词不干净；缓存与查询分支不可靠 | 干净化歌名/歌手，多路查询（酷狗官方接口、LRCLIB 精确/模糊）先到先得，30 天磁盘缓存 |
| 换一首歌歌词就不动了 | 媒体会话状态沉降不足，切歌后仍用上一首的歌词/时间 | 按 (标题, 歌手) 作为曲目键重新取词、重置时钟与画面状态 |
| 打开后「还要等一会才有」 | 每次等网络请求与线程调度 | 直接读酷狗本地 `.krc` 歌词缓存，命中即零网络、零等待；网络仅作回退 |
| 换行「卡卡的」 | 帧间隔与淡入时长偏长，行切换被钳到 150 ms 之后 | 16 ms 帧、100 ms 淡入、上浮 4 px，新行起始亮度 0.55；边界提前 8 ms 布防 |
| 「会慢半拍」、与酷狗不同步 | 酷狗 GSMTC 上报的 `EndTime / MaxSeekTime / Position` 全为 0，`IsPlaybackPositionEnabled=false`，无法得知进度 | `TrackClock`：按曲目从 0 起自行计时，暂停冻结、续播接着走、换曲归零；关闭态岛另加 120 ms ease-out 缓动 |

## 逐行同步是怎么做到的

1. **歌词来源**：酷狗把带毫秒时间戳的 `.krc` 放在配置目录 `LyricPath`（`%APPDATA%\KuGou8\KuGou.ini`，UTF-16LE，常见 `D:\Kugou\Lyric\`）。
   - 文件 = 魔数 `krc1` (4 字节) + 用 16 字节循环密钥 `[0x40,0x47,0x61,0x77,0x5e,0x32,0x74,0x47,0x51,0x36,0x31,0x2d,0xce,0xd2,0x6e,0x69]` 对后续字节做 `b ^ KEY[i % 16]` 异或，再接一段 zlib 流（`miniz_oxide` 解压）。
   - 文本形如 `[ar:..] [ti:..] [offset:..]` 与 `[start_ms,duration_ms]<字偏移,字时长,0>字...`；解析时剥离 `<...>` 标签、按时间排序、取最大 `start+duration` 作为时长。
   - 按文件名（`Artist - Title-hash-id-00000000`）或内部 `ar/ti` 标签得到歌名歌手，复用 `score_kugou` 按歌名/歌手/时长打分取最高。
   - 本机 56 个 `.krc` 全部可解密并命中；与酷狗官方接口给出的 LRC 时间戳只差 0–8 ms（毫秒四舍五入）。
2. **时间来源**：`has_timeline = end > start || max_seek > min_seek`；酷狗不满足，故 `snapshot()` 用 `clock_step()` 自行给出 `position_ms`，`updated_at_ms` 取当前时刻，让 `estimate_position()` 在事件间隙也连续推进。
3. **换行时机**：`live_lyric()` 计算下一个行边界时 `saturating_sub(LYRIC_LEAD_MS)`（8 ms）提前设置一次性定时器，避开 Windows `SetTimer` 约 15 ms 粒度造成的滞后；关闭态岛用 `TIMER_LYRIC` 在「下一帧」和「下一行」间取较近者。

## 构建与使用

```sh
cargo build --release          # 需要 Rust 工具链与 Windows SDK
cargo test -- --skip both_ways_write_the_same
```

- 配置 `data/config.toml`：
  ```toml
  theme = "ocean"

  [music]
  lyrics = true
  ```
- 部署：把 `target\release\pixelperch.exe` 覆盖到运行目录（例如 `D:\PixelPerch\pixelperch.exe`），重启进程即可。产物约 3.37 MB。
- 验证：1460 个单元测试通过（唯一跳过的是需要写注册表、在受限沙箱里会被拒绝的 `controls::registry::tests::both_ways_write_the_same`，与本次改动无关）；真实歌词目录测试 `cargo test live_krc -- --ignored` 检查 56 个文件。

## 已知边界

酷狗始终不上报播放位置，也无法通过 GSMTC seek。**若在歌曲播到一半时才启动本程序**，计时只能从该曲 0:00 起算，歌词会落后于实际进度；常驻运行或在换歌前后启动不受影响。拖动进度条同理，程序无法感知。

## 改动文件

- `src/music/lyrics.rs`：`.krc` 解密/解析、本地目录查找与打分、优先本地命中；保留网络查询与缓存。
- `src/music/session.rs`：`TrackClock` / `clock_step()` 与 `has_timeline` 判定。
- `src/music/panel.rs`：`LYRIC_LEAD_MS=8`、`LYRIC_FADE_MS=100`、`LYRIC_RISE=4.0` 与淡入曲线。
- `src/app.rs`：关闭态岛/任务栏歌词 settle 动画（`LIVE_LYRIC_MS=120`、`LIVE_LYRIC_FRAME_MS=16`、`live_lyric_at`、`live_lyric_fade()`、`closed_lyric_delay(..., anim)`）。
- `Cargo.toml`：新增 `miniz_oxide = "0.8"`（离线 zlib 解压）。
