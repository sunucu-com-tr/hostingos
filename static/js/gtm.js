/* HostingOS — Google Tag Manager / Google Analytics 4 loader (crate::traffic).
   The page includes this file only when an ID is configured:
     <script src="…/gtm.js" data-id="GTM-XXXXXXX" defer></script>   container
     <script src="…/gtm.js" data-id="G-XXXXXXXXXX" defer></script>  GA4 directly
   No inline script: the Content-Security-Policy allows Google's hosts by name. */
(function () {
  "use strict";
  var el = document.currentScript;
  var id = el ? el.getAttribute("data-id") : "";
  if (!/^(GTM-|G-)[A-Z0-9]{4,16}$/.test(id || "")) return;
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
  var load = function () {
    var s = document.createElement("script");
    s.async = true;
    s.src = src;
    document.head.appendChild(s);
  };
  // After the page has rendered: the tag never delays the first paint.
  if (document.readyState === "complete") load();
  else window.addEventListener("load", load, { once: true });
})();
