# CI 里编（见 .github/workflows/release.yml），本地也能编。
#
# 源码锚点 = tag：`source` 指向 `v$pkgver`，所以「同一个 pkgver 编出来的东西永远一样」。
# 改版本 = 改下面这行 pkgver，提交，然后打同名 tag 推上去。
#
# 本地试跑（不想连 GitHub、或 tag 还没推）：
#   git tag v2026.10.01.2                     # tag 得先在本地存在
#   ANTEX_SRC=git+file:///path/to/antex makepkg -f
#
# 装完之后 antex 认哪个客户端：源码里写死 `$HOME/.local/bin/antex-tui`，再退到 PATH 上的
# `opencode2` / `opencode`（src/main.rs 的 resolve client）。所以这里除了装 antex-tui，
# 还放一个 opencode2 软链让它能从 PATH 找到。
pkgname=antex
pkgver=2026.12.11rc2
pkgrel=1
pkgdesc="Ante agent, driven by the opencode v2 TUI (antex)"
arch=('x86_64')
url="https://github.com/jianlongliu/antex"
# 仓库根有 LICENSE（MIT）。vendor/opencode 是上游的 MIT，各是各的。
license=('MIT')
depends=('curl')
# 后端本体不在任何仓库（官方脚本装到 ~/.ante/bin），只能声明成可选依赖。
optdepends=('ante: the agent backend this TUI talks to (installed by its own installer)')
makedepends=('rust' 'bun' 'git')
# `!strip`：bun 编出来的单文件二进制里塞了运行时，别去动它的段。
# `!lto`：makepkg 默认把 `-flto=auto` 塞进 CFLAGS，而本包唯一的 C/汇编依赖 ring
# （reqwest → rustls 带进来的）在 `lld + -Wl,--gc-sections` 下会丢符号
# （`undefined symbol: ring_core_0_17_14__…`，2026-10-14 的 CI 就是这么挂的，见 docs/pitfalls.md）。
# 这个包的结果是 Rust 二进制，LTO 只作用到那个 C 依赖，关掉不影响别处。
options=('!strip' '!lto')

_src="${ANTEX_SRC:-git+https://github.com/jianlongliu/antex.git#tag=v$pkgver}"
source=("$pkgname-$pkgver::$_src")
sha256sums=('SKIP')

build() {
  cd "$srcdir/$pkgname-$pkgver"

  # 垫片本体（ante-sdk 从 crates.io 拉）
  cargo build --release --locked

  # 魔改客户端：界面补丁就在 vendor/opencode 里，直接编
  cd vendor/opencode
  bun install --frozen-lockfile
  cd packages/cli
  # 不给 OPENCODE_VERSION 时上游会拼 `0.0.0-makepkg-<时间戳>`（subtree 里没有
  # git 分支可读），`antex-tui --version` 就会说谎；把 vendor 的 package.json
  # 版本喂进去，跟 script/build-tui.sh 的做法一致。
  export OPENCODE_VERSION="$(grep -m1 '"version"' ../../package.json | sed 's/.*"version": *"\([^"]*\)".*/\1/')"
  bun run script/build.ts --single --skip-web-ui
}

package() {
  cd "$srcdir/$pkgname-$pkgver"

  install -Dm755 target/release/antex "$pkgdir/usr/bin/antex"
  install -Dm755 \
    vendor/opencode/packages/cli/dist/cli-linux-x64/bin/opencode \
    "$pkgdir/usr/bin/antex-tui"
  ln -s antex-tui "$pkgdir/usr/bin/opencode2"
  # Remote/local launcher for the third-party OpenCode (Rune) desktop app.
  # Rune itself is not bundled; point ANTEX_RUNE_BIN at its AppImage/binary
  # when it is not on PATH.
  install -Dm755 script/antex-rune "$pkgdir/usr/bin/antex-rune"
  # User-level unit for the phone/web endpoint. Not enabled by the package;
  # `systemctl --user enable --now antex.service` turns it on.
  install -Dm644 packaging/antex.service \
    "$pkgdir/usr/lib/systemd/user/antex.service"
}
