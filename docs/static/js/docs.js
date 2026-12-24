/* Docs-page chrome: the mobile sidebar disclosure, and keyboard access to
   overflowing code blocks and tables. */
(function () {
  "use strict";
  var nav = document.querySelector(".docs-navigation");
  if (nav) {
    var mq = window.matchMedia("(max-width: 860px)");
    var sync = function () {
      nav.open = !mq.matches;
      nav.setAttribute("data-ready", "");
    };
    sync();
    mq.addEventListener("change", sync);
    document.addEventListener("keydown", function (e) {
      if (e.key === "Escape" && mq.matches && nav.open) nav.open = false;
    });
  }

  /* Only give focus to blocks that actually scroll, so keyboard users get the
     scroll affordance without dozens of extra tab stops. */
  document.querySelectorAll(".document-body table").forEach(function (table) {
    var wrap = document.createElement("div");
    wrap.className = "table-scroll";
    table.before(wrap);
    wrap.appendChild(table);
  });
  var targets = document.querySelectorAll(".document-body pre, .table-scroll");
  if (!targets.length || !window.ResizeObserver) return;
  var ro = new ResizeObserver(function (entries) {
    // Finish layout reads before changing focus attributes.
    var changes = [];
    entries.forEach(function (entry) {
      var el = entry.target;
      var scrolls = el.scrollWidth > el.clientWidth + 1 || el.scrollHeight > el.clientHeight + 1;
      if (el.getAttribute("tabindex") !== (scrolls ? "0" : null)) changes.push({ el, scrolls });
    });
    changes.forEach(function (change) {
      if (change.scrolls) change.el.setAttribute("tabindex", "0");
      else change.el.removeAttribute("tabindex");
    });
  });
  targets.forEach(function (el) { ro.observe(el); });
})();
