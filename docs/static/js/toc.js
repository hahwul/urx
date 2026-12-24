/* The TOC markup comes from Hwaro's native {{ toc }}, so it is already in the
   HTML and works with JS off. This only adds scrollspy, heading anchors, and the
   initial disclosure state at each breakpoint. */
(function () {
  "use strict";
  var rail = document.getElementById("tocRail");
  if (!rail) return;

  var links = rail.querySelectorAll("a[href^='#']");
  if (links.length < 2) { rail.remove(); return; }

  /* --- hover anchors on headings --- */
  document.querySelectorAll(".document-body h2[id], .document-body h3[id]").forEach(function (h) {
    var a = document.createElement("a");
    a.className = "heading-anchor";
    a.href = "#" + h.id;
    a.setAttribute("aria-label", "Link to this section");
    a.textContent = "#";
    h.appendChild(a);
  });

  var mq = window.matchMedia("(max-width: 1199px)");
  function sync() {
    rail.open = !mq.matches;
  }
  sync();
  mq.addEventListener("change", sync);

  /* --- scrollspy --- */
  // Preserve document order even for numeric heading IDs.
  var byId = new Map();
  links.forEach(function (a) {
    var id = a.getAttribute("href").slice(1);
    try { id = decodeURIComponent(id); } catch (err) { /* literal percent */ }
    byId.set(id, a);
  });
  var headings = Array.from(byId.keys(), function (id) {
    return document.getElementById(id);
  }).filter(Boolean);

  if (headings.length && "IntersectionObserver" in window) {
    var offset = 100;   // header height plus a little breathing room

    var active;
    var mark = function () {
      // Find the last heading above the header, defaulting to the first.
      var low = 0, high = headings.length;
      while (low + 1 < high) {
        var mid = Math.floor((low + high) / 2);
        if (headings[mid].getBoundingClientRect().top <= offset) low = mid;
        else high = mid;
      }
      var current = byId.get(headings[low].id);
      if (active === current) return;
      if (active) active.classList.remove("active");
      active = current;
      active.classList.add("active");
    };

    // The observer is only a cheap "something moved" signal; mark() does the work.
    var spy = new IntersectionObserver(mark, {
      rootMargin: "-" + offset + "px 0px 0px 0px",
      threshold: [0, 1]
    });
    function observeWhenOpen() {
      if (!rail.open) {
        spy.disconnect();
        return;
      }
      // observe() delivers an initial callback, including after reopening.
      headings.forEach(function (h) { spy.observe(h); });
    }
    observeWhenOpen();
    rail.addEventListener("toggle", observeWhenOpen);
  }

  rail.addEventListener("click", function (event) {
    if (mq.matches && event.target.closest("a")) rail.open = false;
  });
})();
