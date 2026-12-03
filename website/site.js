(() => {
  "use strict";

  const ENGLISH = (document.documentElement.lang || "").toLowerCase().startsWith("en");
  const COPIED = ENGLISH ? "Copied" : "已复制";
  const FAILED = ENGLISH ? "Copy failed" : "复制失败";
  const COPY = ENGLISH ? "Copy" : "复制";

  const MANUAL = {
    arch: "pkexec pacman -U antex-<version>-1-x86_64.pkg.tar.zst",
    macos:
      "curl -LO https://github.com/jianlongliu/antex/releases/download/v<version>/antex-<version>-macos-arm64.tar.gz\n" +
      "tar -xzf antex-<version>-macos-arm64.tar.gz\n" +
      "install -m 755 antex-<version>-macos-arm64/bin/* ~/.local/bin/\n" +
      "xattr -c ~/.local/bin/antex",
  };

  const copyText = async (text) => {
    if (navigator.clipboard && window.isSecureContext) {
      await navigator.clipboard.writeText(text);
      return;
    }
    const area = document.createElement("textarea");
    area.value = text;
    area.setAttribute("readonly", "");
    area.style.position = "fixed";
    area.style.opacity = "0";
    document.body.appendChild(area);
    area.select();
    document.execCommand("copy");
    area.remove();
  };

  const flash = (button, label) => {
    const original = button.dataset.originalLabel || button.textContent;
    button.dataset.originalLabel = original;
    button.textContent = label;
    button.dataset.copied = "true";
    window.setTimeout(() => {
      button.textContent = original;
      delete button.dataset.copied;
    }, 1600);
  };

  const codeOf = (button) => {
    const command = button.closest(".command");
    return command ? command.querySelector("[data-command]") : null;
  };

  document.querySelectorAll("button[data-copy]").forEach((button) => {
    const code = codeOf(button);
    if (!code) return;
    button.addEventListener("click", async () => {
      try {
        await copyText(code.textContent);
        flash(button, COPIED);
      } catch {
        flash(button, FAILED);
      }
    });
  });

  document.querySelectorAll("[data-command-set]").forEach((block) => {
    const code = block.querySelector("[data-command]");
    if (!code) return;
    const buttons = Array.from(block.querySelectorAll("[data-platform]"));

    buttons.forEach((button) => {
      button.addEventListener("click", () => {
        const platform = button.dataset.platform;
        if (!MANUAL[platform]) return;
        code.textContent = MANUAL[platform];
        buttons.forEach((item) => {
          item.setAttribute("aria-pressed", String(item === button));
        });
        const copy = block.querySelector("[data-copy]");
        if (copy) {
          delete copy.dataset.copied;
          copy.textContent = COPY;
        }
      });
    });
  });

  document.querySelectorAll("[data-copy-first]").forEach((button) => {
    button.addEventListener("click", async () => {
      const target = document.querySelector("[data-command]");
      if (!target) return;
      try {
        await copyText(target.textContent);
        flash(button, COPIED);
      } catch {
        flash(button, FAILED);
      }
    });
  });
})();
