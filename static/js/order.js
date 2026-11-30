/* Configurator enhancements (cart/configure.html). The page works without
   this file: the form posts, the number inputs take quantities, the plan
   cards are links and the phone summary opens with a checkbox. Here:

   [data-qty-step][data-qty-for]  −/+ buttons of a quantity stepper
   input[type=range][data-qty-for] slider kept in step with its number input
   a[data-plan-link]              switching plans keeps the cycle and the
                                  choices that the other plan also has
   Escape                         closes the phone summary sheet

   Every change ends in a bubbling "change" event, so htmx re-quotes the
   summary (the form's hx-trigger). No price is computed here. */
(function () {
  "use strict";
  var doc = document;

  function clamp(input, n) {
    var min = input.min === "" ? -Infinity : Number(input.min);
    var max = input.max === "" ? Infinity : Number(input.max);
    if (isNaN(n)) n = isFinite(min) ? min : 0;
    return Math.min(Math.max(n, min), max);
  }

  function sync(input) {
    var id = input.id;
    doc.querySelectorAll('input[type="range"][data-qty-for="' + id + '"]').forEach(function (r) {
      r.value = input.value;
    });
    doc.querySelectorAll('[data-qty-step][data-qty-for="' + id + '"]').forEach(function (b) {
      var step = Number(b.getAttribute("data-qty-step"));
      var v = Number(input.value);
      b.disabled = (step < 0 && input.min !== "" && v <= Number(input.min)) ||
        (step > 0 && input.max !== "" && v >= Number(input.max));
    });
  }

  function setQty(input, n) {
    var v = String(clamp(input, n));
    if (input.value === v) return;
    input.value = v;
    sync(input);
    input.dispatchEvent(new Event("change", { bubbles: true }));
  }

  doc.addEventListener("click", function (ev) {
    var btn = ev.target.closest && ev.target.closest("[data-qty-step][data-qty-for]");
    if (btn) {
      var input = doc.getElementById(btn.getAttribute("data-qty-for"));
      if (input) setQty(input, Number(input.value) + Number(btn.getAttribute("data-qty-step")));
      return;
    }
    var link = ev.target.closest && ev.target.closest("a[data-plan-link]");
    if (link && !ev.defaultPrevented && ev.button === 0 &&
        !(ev.metaKey || ev.ctrlKey || ev.shiftKey || ev.altKey)) {
      var form = doc.getElementById("configure");
      if (!form) return;
      var url = new URL(link.href, window.location.href);
      new FormData(form).forEach(function (value, name) {
        // Secrets, the token and add-on ticks stay out of the address.
        if (name === "csrf_token" || name === "epp" || name.indexOf("addon_") === 0) return;
        if (typeof value !== "string" || value === "") return;
        url.searchParams.set(name, value);
      });
      ev.preventDefault();
      window.location.assign(url.toString());
    }
  });

  doc.addEventListener("input", function (ev) {
    var t = ev.target;
    if (t.matches && t.matches('input[type="range"][data-qty-for]')) {
      var input = doc.getElementById(t.getAttribute("data-qty-for"));
      if (input) {
        input.value = t.value;
        sync(input);
      }
    } else if (t.matches && t.matches(".stepper__input")) {
      sync(t);
    }
  });

  doc.addEventListener("change", function (ev) {
    var t = ev.target;
    if (t.matches && t.matches(".stepper__input")) {
      var v = String(clamp(t, Number(t.value)));
      if (t.value !== v) t.value = v;
      sync(t);
    }
  }, true);

  doc.addEventListener("keydown", function (ev) {
    if (ev.key !== "Escape") return;
    var sheet = doc.getElementById("cfg-sheet");
    if (sheet && sheet.checked) {
      sheet.checked = false;
      var bar = doc.querySelector(".cfg-bar__sum");
      if (bar) sheet.focus();
    }
  });

  function init() {
    doc.querySelectorAll(".stepper__input").forEach(sync);
    // The slider is for pointers; keyboard users have the stepper.
  }
  if (doc.readyState === "loading") doc.addEventListener("DOMContentLoaded", init);
  else init();
})();
