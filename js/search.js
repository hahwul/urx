/* Client-side docs search over /search.json, which Hwaro already generates.
   No dependency: the scoring below is small enough not to justify one. */
(function () {
  "use strict";
  var opener, overlay, input, results, index = null, active = -1, rows = [];

  // Keep the original text for snippets and fold each page once per load.
  function prepare(item) {
    if (typeof item.url !== "string" || !item.url || new URL(item.url, document.baseURI).origin !== location.origin) {
      throw new Error("Invalid search result URL");
    }
    return {
      title: item.title || "",
      content: item.content || "",
      url: item.url,
      lowerTitle: (item.title || "").toLowerCase(),
      lowerContent: (item.content || "").toLowerCase()
    };
  }

  function score(item, terms) {
    var title = item.lowerTitle;
    var total = 0;
    for (var i = 0; i < terms.length; i++) {
      var t = terms[i];
      var ti = title.indexOf(t);
      if (ti !== -1) {
        total += 1000 - Math.min(ti, 100);
        if (ti === 0 || /[^a-z0-9]/.test(title.charAt(ti - 1))) total += 200;
        if (title === t) total += 400;
      } else {
        var ci = item.lowerContent.indexOf(t);
        if (ci === -1) return -1;
        total += 100 - Math.min(90, Math.floor(ci / 24));
      }
    }
    return total;
  }

  function esc(s) {
    return s.replace(/[&<>"]/g, function (c) {
      return { "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;" }[c];
    });
  }

  function patternFor(terms) {
    var alternatives = Array.from(new Set(terms))
      .sort(function (a, b) { return b.length - a.length; })
      .map(function (t) { return t.replace(/[.*+?^${}()|[\]\\]/g, "\\$&"); });
    return new RegExp(alternatives.join("|"), "gi");
  }

  // Match only the source text. Later terms must never match tags or entities.
  function mark(text, pattern) {
    var out = "", end = 0;
    for (var match of text.matchAll(pattern)) {
      out += esc(text.slice(end, match.index)) + "<mark>" + esc(match[0]) + "</mark>";
      end = match.index + match[0].length;
    }
    return out + esc(text.slice(end));
  }

  function snippet(item, first, pattern) {
    var content = item.content;
    var at = item.lowerContent.indexOf(first);
    var start = Math.max(0, at - 60);
    var end = at === -1 ? 120 : at + 100;
    return (start ? "..." : "") + mark(content.slice(start, end), pattern) + (end < content.length ? "..." : "");
  }

  var lastQuery, loading = false, composing = false, scrolled = false;
  function render(query) {
    if (!index || composing || query === lastQuery || !overlay.classList.contains("open")) return;
    lastQuery = query;
    // Avoid forcing layout on every keystroke. Scroll may also come from a wheel or touch.
    if (scrolled || active > 0) results.scrollTop = 0;
    scrolled = false;
    var terms = query.toLowerCase().split(/\s+/).filter(Boolean);
    rows = [];
    active = -1;
    if (!terms.length) {
      results.replaceChildren();
      return;
    }

    var hits = [];
    index.forEach(function (item) {
      var s = score(item, terms);
      if (s > 0) hits.push({ item: item, score: s });
    });
    hits.sort(function (a, b) { return b.score - a.score; });

    if (!hits.length) {
      results.innerHTML = '<li class="search-empty">No matches for &ldquo;' + esc(query) + '&rdquo;</li>';
      return;
    }
    var pattern = patternFor(terms);
    hits.slice(0, 10).forEach(function (hit) {
      var li = document.createElement("li");
      li.innerHTML =
        '<a>' +
        '<span class="search-result-title">' + mark(hit.item.title, pattern) + "</span>" +
        '<span class="search-result-snippet">' + snippet(hit.item, terms[0], pattern) + "</span></a>";
      li.firstElementChild.href = hit.item.url;
      rows.push(li);
    });
    active = 0;
    rows[0].classList.add("active");
    results.replaceChildren(...rows);
  }

  function move(i) {
    if (!rows.length) return;
    if (active >= 0) rows[active].classList.remove("active");
    active = (i + rows.length) % rows.length;
    rows[active].classList.add("active");
    rows[active].scrollIntoView({ block: "nearest" });
  }

  // Closing and reopening while the request is pending shares the same load.
  async function loadIndex() {
    if (loading) return;
    loading = true;
    var controller = new AbortController();
    var timer = setTimeout(function () { controller.abort(); }, 15000);
    try {
      var response = await fetch(overlay.dataset.indexUrl, { signal: controller.signal });
      if (!response.ok) throw new Error("Search index unavailable");
      var data = await response.json();
      var pages = Array.isArray(data) ? data : data.pages;
      if (!Array.isArray(pages)) throw new Error("Invalid search index");
      index = pages.map(prepare);
    } catch (err) {
      if (overlay.classList.contains("open")) {
        results.innerHTML = '<li class="search-empty">Search unavailable. Reopen to retry.</li>';
      }
      return;
    } finally {
      clearTimeout(timer);
      loading = false;
    }
    render(input.value.trim());
  }

  function open() {
    opener = document.activeElement;
    overlay.classList.add("open");
    document.documentElement.classList.add("search-lock");
    input.value = "";
    input.focus();
    if (!index) loadIndex();
  }

  function close() {
    overlay.classList.remove("open");
    document.documentElement.classList.remove("search-lock");
    rows = [];
    active = -1;
    lastQuery = undefined;
    composing = false;
    results.replaceChildren();
    if (opener) opener.focus();
  }

  document.addEventListener("DOMContentLoaded", function () {
    overlay = document.getElementById("searchOverlay");
    input = document.getElementById("searchInput");
    results = document.getElementById("searchResults");
    if (!overlay || !input || !results) return;

    document.addEventListener("click", function (e) {
      if (e.target.closest("[data-search-open]")) { e.preventDefault(); open(); }
      else if (e.target === overlay) close();
    });

    function update() { render(input.value.trim()); }
    results.addEventListener("scroll", function () { scrolled = results.scrollTop > 0; });
    input.addEventListener("input", update);
    input.addEventListener("compositionstart", function () { composing = true; });
    input.addEventListener("compositionend", function () {
      composing = false;
      update();
    });

    document.addEventListener("keydown", function (e) {
      if (e.isComposing) return;
      var isOpen = overlay.classList.contains("open");
      if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === "k") {
        e.preventDefault();
        isOpen ? close() : open();
        return;
      }
      if (!isOpen) return;
      if (e.key === "Tab") {
        var last = results.querySelector("li:last-child a") || input;
        if (e.shiftKey && document.activeElement === input) { e.preventDefault(); last.focus(); }
        if (!e.shiftKey && document.activeElement === last) { e.preventDefault(); input.focus(); }
      }
      if (e.key === "Escape") { e.preventDefault(); close(); }
      else if (e.key === "ArrowDown") { e.preventDefault(); move(active + 1); }
      else if (e.key === "ArrowUp") { e.preventDefault(); move(active - 1); }
      else if (e.key === "Enter" && active >= 0 && e.target === input) {
        e.preventDefault();
        var a = rows[active].querySelector("a");
        if (a) window.location.href = a.getAttribute("href");
      }
    });

    /* The nav shows the Apple key by default; correct it elsewhere. */
    if (!/Mac|iPhone|iPad/.test(navigator.platform)) {
      document.querySelectorAll(".search-btn kbd").forEach(function (k) { k.textContent = "Ctrl K"; });
    }
  });
})();
