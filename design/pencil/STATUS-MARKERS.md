# Luvia Pencil 源稿状态

更新日期：2026-12-04（Asia/Shanghai）

`design/pencil/luvia.pen` 是官方 Pencil 源稿。2026-12-04 Misaka 确认 2026-11-13 原生化修订为正式稿，并去掉此前的待验收标记。

## 官方源稿 `luvia.pen`

- 内容：2026-11-13 01:12（Asia/Shanghai）原生化修订。在已定稿帧集合上，把剩余位图改为原生图层。源稿内没有 image fill，也不引用位图文件。
- sha256：`d4744771c549a8c34f368d40399f571326f125efac232a9e740d21373b352d14`
- 大小：2050190 bytes
- git blob：`d007ab13521dc98a9a989e680af7143c34b8ff31`（归档提交 `5c966ec`）
- 状态：**官方源稿**（2026-12-04 确认）

2026-11-19 的 `62048a5` 曾在六个文本节点写入 `fontWeight: "normal"`（sha256 `00a4e770fd5be118bcf1f76a3a27fb9917b11c41edfea5bba0334c6445920a57`，2050462 bytes）。确认的官方字节是 d474，工作树已恢复为该内容。那六个字段仍可从 `62048a5` 查看。

## 已从工作树移除

- `luvia-ba9bd691-approved-baseline.pen`：2026-11-10 源稿的工作区副本。sha256 `ba9bd6910bb2933bdaed94f8543629a38ade95bc9bfe69b56d9fa822edb9a1b2`，1811557 bytes，git blob `fda8735d28a24d81a22063b8b928d4e6bacc74ea`。与当时入库的 `luvia.pen` 逐字节相同。文件已删除；git 历史可取回（`10cd76d`，树 `a1375f93a1fe0614aeaa89362b5efe307b631af7` 的 `design/pencil/luvia.pen`）。
- `assets/`：ba9bd 源稿的转场与配对位图。官方 d474 源稿不引用它们。目录已删除，git 历史保留。

## 仍在树里、但不是 d474 导出

这些路径本轮没有改字节：

- `png/`：2026-11-10 随 `10cd76d` 入库的 Pencil 导出，对应 `.pen` sha256 `ba9bd6910bb2933bdaed94f8543629a38ade95bc9bfe69b56d9fa822edb9a1b2`。**不是** d474 的导出。
- `compare-small.png`：同一时期的 ba9bd 对照图。**不是** d474 的导出。
- `docs/`：规格文档。图文冲突时仍按这些文档。它们不是 d474 的新导出。

## 相对 ba9bd 导出有画面差的帧

2026-11-13 静态对照里 before≠after、且没有单独的 d474 全帧新导出（不要用 `png/` 冒充新导出）：

- `lv-and-05-transition` 全帧
- `lv-ios-05-transition` 全帧
- `lv-ios-01-pair` 全帧
- `sec-lv-and-01-pair`、`sec-lv-ios-01-pair` 局部

这些差留在官方源稿里。动效没有单独的新导出。

## 仍未定稿、不在本源稿实现集

- mux-concepts D 整包（含 Android Diff 等）
- iOS 机器页 B/C
- `final-rev/workspace/` 筛选合并方向（未选之前，Android 筛选按 HANDOFF §5 FilterChip）
