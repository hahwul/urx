/* Copy button on every code block.
   The <pre> is wrapped in .code-block first: an absolutely-positioned child of a
   scrolling <pre> slides out of view on long lines. */
(function () {
  "use strict";
  var CLIP = '<svg class="clip" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><rect x="9" y="9" width="11" height="11" rx="2"/><path d="M5 15V5a2 2 0 0 1 2-2h10"/></svg>';
  var CHECK = '<svg class="check" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="m5 13 4 4L19 7"/></svg>';

  function copy(text) {
    if (navigator.clipboard && window.isSecureContext) {
      // Can still reject: unfocused document, or permission denied.
      return navigator.clipboard.writeText(text).catch(function () { return legacyCopy(text); });
    }
    return legacyCopy(text);
  }

  // http:// previews have no clipboard API, and the modern one is not guaranteed.
  function legacyCopy(text) {
    return new Promise(function (resolve, reject) {
      var ta = document.createElement("textarea");
      ta.value = text;
      ta.style.cssText = "position:fixed;top:-9999px";
      document.body.appendChild(ta);
      var focused = document.activeElement;
      try {
        ta.select();
        document.execCommand("copy") ? resolve() : reject();
      } finally {
        ta.remove();
        if (focused) focused.focus({ preventScroll: true });
      }
    });
  }

  // Parse the two SVGs once, even on pages with many examples.
  var button = document.createElement("button");
  button.className = "code-copy";
  button.type = "button";
  button.setAttribute("aria-label", "Copy code");
  button.innerHTML = CLIP + CHECK;

  document.querySelectorAll(".document-body pre > code, .sample-card pre > code").forEach(function (code) {
    var pre = code.parentNode;
    if (pre.parentNode.classList.contains("code-block")) return;

    var wrap = document.createElement("div");
    wrap.className = "code-block";
    pre.parentNode.insertBefore(wrap, pre);
    wrap.appendChild(pre);

    wrap.appendChild(button.cloneNode(true));
  });

  var timers = new WeakMap();
  document.getElementById("main").addEventListener("click", function (event) {
    var btn = event.target.closest(".code-copy");
    if (!btn) return;
    var code = btn.parentNode.querySelector("pre > code");
    copy(code.textContent).then(function () {
      btn.classList.add("copied");
      btn.setAttribute("aria-label", "Copied");
      clearTimeout(timers.get(btn));
      timers.set(btn, setTimeout(function () {
        btn.classList.remove("copied");
        btn.setAttribute("aria-label", "Copy code");
        timers.delete(btn);
      }, 1600));
    }).catch(function () {});
  });
})();
