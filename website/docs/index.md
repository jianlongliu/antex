# antex 技术文档

antex 是 Ante 与 OpenTUI / Android / Rune 之间的协议垫片。这里收五份细节分册：实现过程、协议坑、客户端补丁、移动端和 Rune 桌面端；它们是 [README](https://github.com/jianlongliu/antex/blob/master/README.md) 的细节分册，不是入门材料。站点首页见 [antex 站点](../index.html)。

<div class="docs-route">
  <a class="docs-stop" href="implementation.html">
    <span class="docs-num">01 · 实现</span>
    <strong>实现与验收</strong>
    <span>事件顺序、审批、提问表单、记录回读、遥测与验收开关。</span>
  </a>
  <a class="docs-stop" href="pitfalls.html">
    <span class="docs-num">02 · 协议</span>
    <strong>坑与协议约定</strong>
    <span>v2 API 约定、事件名、关键坑、Herdr 集成与权威出处。</span>
  </a>
  <a class="docs-stop" href="client-patches.html">
    <span class="docs-num">03 · 客户端</span>
    <strong>客户端补丁与上游魔改</strong>
    <span>首页 logo、语言、入口、补丁清单、怎么跟上游同步。</span>
  </a>
  <a class="docs-stop" href="mobile.html">
    <span class="docs-num">04 · 手机</span>
    <strong>移动端</strong>
    <span>官方 Android App 配对、同一会话、网络与安全。</span>
  </a>
  <a class="docs-stop" href="rune.html">
    <span class="docs-num">05 · Rune</span>
    <strong>Rune 桌面端</strong>
    <span>Add server、Review、Terminal、Open file、图片与已知限制。</span>
  </a>
</div>

## 使用前提

- 先装好 [Ante](https://github.com/AntigmaLabs/ante)；antex 不打包后端。
- 支持 Arch Linux x86_64 与 macOS Apple Silicon；其他平台没有实测。
- 手机端使用官方 OpenCode Android App（`ai.opencode.mobilecode`，Android 13+），通过二维码配对同一个常驻服务，见 [移动端](mobile.md)。
- 桌面端使用 OpenCode Rune 自带的 `Settings → Servers → Add server` 接入同一个服务，见 [Rune 桌面端](rune.md)。
- 文档随源码走：正文在仓库的 `docs/`，站点只做渲染。
