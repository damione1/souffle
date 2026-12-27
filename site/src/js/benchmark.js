/* Dictation language of a block: its picker shows one panel at a time. The block
   names the attribute that puts a panel away: "hidden", or "data-off" where the
   panel's own display would win over it. */
(function () {
  "use strict";
  document.querySelectorAll("[data-dictation]").forEach(function (block) {
    var away = block.getAttribute("data-dictation");
    var select = block.querySelector("[data-dictation-picker] select");
    var shortcuts = block.querySelectorAll("[data-dictation-shortcut]");
    var face = block.querySelector("[data-dictation-face]");
    var status = block.querySelector("[data-dictation-status]");
    function show(announce) {
      var option = select.options[select.selectedIndex];
      var listed = true;
      shortcuts.forEach(function (button) {
        var on = button.getAttribute("data-dictation-shortcut") === select.value;
        button.setAttribute("aria-pressed", String(on));
        if (on) listed = false;
      });
      face.parentNode.classList.toggle("is-on", listed);
      face.textContent = listed ? option.getAttribute("data-brief") || option.text : face.getAttribute("data-dictation-face");
      block.querySelectorAll("[data-dictation-panel]").forEach(function (panel) {
        var off = panel.getAttribute("data-dictation-panel") !== select.value;
        panel.toggleAttribute(away, off);
        if (off || !announce) return;
        status.textContent = option.text + ": " + panel.querySelector("[data-best]").textContent;
      });
    }
    select.addEventListener("change", function () { show(true); });
    shortcuts.forEach(function (button) {
      button.addEventListener("click", function () {
        select.value = button.getAttribute("data-dictation-shortcut");
        show(true);
      });
    });
    // A browser may restore the previous choice when coming back to the page.
    window.addEventListener("pageshow", function () { show(false); });
  });
})();

/* Closed details do not print. */
window.addEventListener("beforeprint", function () {
  document.querySelectorAll(".bm-details").forEach(function (item) { item.open = true; });
});
