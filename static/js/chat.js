/* HostingOS — website chat assistant widget (crate::visitor_chat).
   The page includes this file only when the company's assistant is on and
   the visitor is not signed in:
     <script src="…/chat.js" data-name="…" data-greeting="…" data-open="…"
             data-close="…" data-placeholder="…" data-send="…" data-typing="…"
             data-notice="…" data-error="…" data-busy="…" data-limit="…" defer></script>
   POST /chat/send {text, page, lang} stores a message; GET /chat/state
   returns {messages: [{role, text, html}], pending}. The assistant's answers
   arrive as sanitised HTML from the server; the visitor's own text is shown
   as text. No inline script or style (strict CSP): see static/css/chat.css. */
(function () {
  "use strict";
  var el = document.currentScript;
  if (!el || !window.fetch) return;
  var attr = function (name) { return (el.getAttribute("data-" + name) || "").trim(); };
  var doc = document;
  var OPEN_KEY = "hos-chat-open";

  var csrf = function () {
    var m = doc.querySelector('meta[name="csrf-token"]');
    return m ? m.getAttribute("content") : "";
  };
  var sprite = function () {
    var m = doc.querySelector('meta[name="hos-icons"]');
    return m ? m.getAttribute("content") : "/static/img/icons.svg";
  };
  var icon = function (name) {
    var ns = "http://www.w3.org/2000/svg";
    var svg = doc.createElementNS(ns, "svg");
    svg.setAttribute("class", "icon");
    svg.setAttribute("aria-hidden", "true");
    var use = doc.createElementNS(ns, "use");
    use.setAttribute("href", sprite() + "#" + name);
    svg.appendChild(use);
    return svg;
  };
  var node = function (tag, cls, text) {
    var n = doc.createElement(tag);
    if (cls) n.className = cls;
    if (text) n.textContent = text;
    return n;
  };

  var launcher, panel, log, input, sendBtn, status, typing;
  var shown = 0;        // messages already in the log
  var pending = false;
  var timer = null;
  var loaded = false;

  var scrollDown = function () { log.scrollTop = log.scrollHeight; };

  var bubble = function (m) {
    var b = node("div", "chat__msg chat__msg--" + (m.role === "visitor" ? "me" : "bot"));
    if (m.role === "visitor") {
      b.textContent = m.text;
    } else {
      b.innerHTML = m.html;
      var links = b.querySelectorAll("a[href]");
      for (var i = 0; i < links.length; i++) links[i].setAttribute("target", "_blank");
    }
    return b;
  };

  var setTyping = function (on) {
    if (on && !typing) {
      typing = node("div", "chat__msg chat__msg--bot chat__typing");
      typing.setAttribute("aria-label", attr("typing"));
      for (var i = 0; i < 3; i++) typing.appendChild(node("span"));
      log.appendChild(typing);
      scrollDown();
    } else if (!on && typing) {
      typing.remove();
      typing = null;
    }
  };

  var note = function (text) {
    status.textContent = text || "";
    status.hidden = !text;
  };

  var render = function (data) {
    var list = data.messages || [];
    setTyping(false);
    for (var i = shown; i < list.length; i++) log.appendChild(bubble(list[i]));
    shown = list.length;
    pending = !!data.pending;
    setTyping(pending);
    sendBtn.disabled = pending;
    scrollDown();
    if (pending) schedule();
  };

  var schedule = function () {
    clearTimeout(timer);
    timer = setTimeout(poll, 2000);
  };

  var poll = function () {
    fetch("/chat/state", { credentials: "same-origin", headers: { Accept: "application/json" } })
      .then(function (r) { return r.ok ? r.json() : Promise.reject(r.status); })
      .then(render)
      .catch(function () { if (pending) schedule(); });
  };

  var send = function () {
    var text = input.value.trim();
    if (!text || pending) return;
    note("");
    input.value = "";
    // Show it at once; the server's list replaces nothing, it only appends.
    log.appendChild(bubble({ role: "visitor", text: text }));
    shown += 1;
    pending = true;
    sendBtn.disabled = true;
    setTyping(true);
    fetch("/chat/send", {
      method: "POST",
      credentials: "same-origin",
      headers: { "Content-Type": "application/json", Accept: "application/json", "X-CSRF-Token": csrf() },
      body: JSON.stringify({
        text: text,
        page: location.pathname,
        lang: doc.documentElement.getAttribute("lang") || ""
      })
    })
      .then(function (r) {
        if (r.ok) return r.json();
        return Promise.reject(r.status);
      })
      .then(function (data) {
        // The server list includes the message just shown.
        render(data);
      })
      .catch(function (code) {
        pending = false;
        sendBtn.disabled = false;
        setTyping(false);
        // The message was not stored: take the bubble back.
        if (log.lastChild) log.lastChild.remove();
        shown -= 1;
        input.value = text;
        note(code === 429 ? attr("limit") : code === 409 ? attr("busy") : attr("error"));
      });
  };

  var build = function () {
    panel = node("section", "chat__panel");
    panel.setAttribute("role", "dialog");
    panel.setAttribute("aria-label", attr("name"));
    panel.hidden = true;

    var head = node("header", "chat__head");
    head.appendChild(node("strong", "chat__title", attr("name")));
    var close = node("button", "chat__close");
    close.type = "button";
    close.setAttribute("aria-label", attr("close"));
    close.appendChild(icon("x"));
    close.addEventListener("click", function () { toggle(false); });
    head.appendChild(close);

    log = node("div", "chat__log");
    log.setAttribute("aria-live", "polite");
    var greeting = attr("greeting");
    if (greeting) log.appendChild(node("div", "chat__msg chat__msg--bot", greeting));

    status = node("p", "chat__status");
    status.setAttribute("role", "alert");
    status.hidden = true;

    var form = node("form", "chat__form");
    input = node("textarea", "chat__input");
    input.rows = 1;
    input.maxLength = 1000;
    input.placeholder = attr("placeholder");
    input.setAttribute("aria-label", attr("placeholder"));
    input.addEventListener("keydown", function (ev) {
      if (ev.key === "Enter" && !ev.shiftKey && !ev.isComposing) {
        ev.preventDefault();
        send();
      }
    });
    sendBtn = node("button", "chat__send");
    sendBtn.type = "submit";
    sendBtn.setAttribute("aria-label", attr("send"));
    sendBtn.appendChild(icon("send"));
    form.appendChild(input);
    form.appendChild(sendBtn);
    form.addEventListener("submit", function (ev) { ev.preventDefault(); send(); });

    panel.appendChild(head);
    panel.appendChild(log);
    panel.appendChild(status);
    panel.appendChild(form);
    panel.appendChild(node("p", "chat__notice", attr("notice")));
    doc.body.appendChild(panel);
  };

  var toggle = function (open) {
    if (open && !panel) build();
    if (!panel) return;
    panel.hidden = !open;
    launcher.setAttribute("aria-expanded", open ? "true" : "false");
    launcher.hidden = open;
    try { sessionStorage.setItem(OPEN_KEY, open ? "1" : "0"); } catch (e) {}
    if (open) {
      if (!loaded) { loaded = true; poll(); }
      input.focus();
    } else {
      clearTimeout(timer);
      launcher.focus();
    }
  };

  var start = function () {
    launcher = node("button", "chat__launcher");
    launcher.type = "button";
    launcher.setAttribute("aria-expanded", "false");
    launcher.setAttribute("aria-label", attr("open"));
    launcher.appendChild(icon("message-circle"));
    launcher.appendChild(node("span", "", attr("open")));
    launcher.addEventListener("click", function () { toggle(true); });
    doc.body.appendChild(launcher);
    var was = "";
    try { was = sessionStorage.getItem(OPEN_KEY) || ""; } catch (e) {}
    if (was === "1") toggle(true);
  };

  if (doc.body) start();
  else doc.addEventListener("DOMContentLoaded", start);
})();
