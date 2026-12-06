/* HostingOS — Google Tag Manager / Google Analytics 4 loader (crate::traffic).
   The page includes this file only when an ID is configured:
     <script src="…/gtm.js" data-id="GTM-XXXXXXX" data-text="…" data-accept="…"
             data-decline="…" data-policy="/cookies" data-policy-label="…" defer></script>
   Google's code is loaded only after the visitor accepted analytics cookies.
   The choice is kept in the `hos_consent` cookie (`a1` accepted, `a0`
   declined) for 180 days; opening a page with `#cookie-settings` shows the
   banner again. No inline script: the Content-Security-Policy allows
   Google's hosts by name. */
(function () {
  "use strict";
  var el = document.currentScript;
  var id = el ? el.getAttribute("data-id") : "";
  if (!/^(GTM-|G-)[A-Z0-9]{4,16}$/.test(id || "")) return;
  var COOKIE = "hos_consent";
  var attr = function (name) { return (el.getAttribute(name) || "").trim(); };

  var choice = function () {
    var m = document.cookie.match(/(?:^|;\s*)hos_consent=(a[01])(?:;|$)/);
    return m ? m[1] : "";
  };
  var remember = function (value) {
    var secure = location.protocol === "https:" ? "; Secure" : "";
    document.cookie = COOKIE + "=" + value + "; Path=/; Max-Age=15552000; SameSite=Lax" + secure;
  };

  var loaded = false;
  var load = function () {
    if (loaded) return;
    loaded = true;
    window.dataLayer = window.dataLayer || [];
    window.gtag = window.gtag || function () { window.dataLayer.push(arguments); };
    window.gtag("js", new Date());
    var src;
    if (id.indexOf("GTM-") === 0) {
      window.dataLayer.push({ "gtm.start": new Date().getTime(), event: "gtm.js" });
      src = "https://www.googletagmanager.com/gtm.js?id=" + id;
    } else {
      window.gtag("config", id);
      src = "https://www.googletagmanager.com/gtag/js?id=" + id;
    }
    var s = document.createElement("script");
    s.async = true;
    s.src = src;
    document.head.appendChild(s);
  };

  var banner = null;
  var hide = function () {
    if (banner) { banner.remove(); banner = null; }
  };
  var show = function () {
    if (banner || !document.body) return;
    banner = document.createElement("section");
    banner.className = "consent";
    banner.setAttribute("role", "region");
    banner.setAttribute("aria-label", attr("data-policy-label") || "Cookies");
    var text = document.createElement("p");
    text.className = "consent__text";
    text.textContent = attr("data-text") + " ";
    var policy = attr("data-policy");
    if (policy && (policy.charAt(0) === "/" || policy.indexOf("https://") === 0)) {
      var link = document.createElement("a");
      link.href = policy;
      link.textContent = attr("data-policy-label");
      text.appendChild(link);
    }
    var actions = document.createElement("div");
    actions.className = "consent__actions";
    var button = function (label, cls, value) {
      var b = document.createElement("button");
      b.type = "button";
      b.className = cls;
      b.textContent = label;
      b.addEventListener("click", function () {
        remember(value);
        hide();
        if (value === "a1") load();
      });
      return b;
    };
    // Both choices are equally easy to make.
    actions.appendChild(button(attr("data-decline"), "btn btn--soft btn--sm", "a0"));
    actions.appendChild(button(attr("data-accept"), "btn btn--primary btn--sm", "a1"));
    banner.appendChild(text);
    banner.appendChild(actions);
    document.body.appendChild(banner);
  };

  var start = function () {
    var c = choice();
    if (c === "a1") load();
    if (!c || location.hash === "#cookie-settings") show();
  };
  window.addEventListener("hashchange", function () {
    if (location.hash === "#cookie-settings") show();
  });
  // After the page has rendered: neither the banner nor the tag delays the
  // first paint.
  if (document.readyState === "complete") start();
  else window.addEventListener("load", start, { once: true });
})();
