(() => {
  const body = document.body;
  const openBtn = document.querySelector("[data-sidebar-toggle]");
  const closeTargets = document.querySelectorAll("[data-sidebar-close]");
  const setOpen = (open) => {
    body.classList.toggle("sidebar-open", open);
    if (openBtn) openBtn.setAttribute("aria-expanded", open ? "true" : "false");
  };
  if (openBtn) openBtn.addEventListener("click", () => setOpen(!body.classList.contains("sidebar-open")));
  closeTargets.forEach((el) => el.addEventListener("click", () => setOpen(false)));
  document.addEventListener("keydown", (e) => { if (e.key === "Escape") setOpen(false); });

  // Confirmation for destructive or connectivity-affecting forms.
  document.querySelectorAll("form[data-confirm]").forEach((form) => {
    form.addEventListener("submit", (e) => {
      const message = form.getAttribute("data-confirm") || "Lanjutkan aksi ini?";
      if (!window.confirm(message)) e.preventDefault();
    });
  });

  // Preserve selected bucket / query params for auto-submit filters.
  document.querySelectorAll("[data-auto-submit]").forEach((el) => {
    el.addEventListener("change", () => { if (el.form) el.form.submit(); });
  });

  // Copy-to-clipboard helpers.
  document.querySelectorAll("[data-copy]").forEach((btn) => {
    btn.addEventListener("click", async () => {
      const target = document.querySelector(btn.getAttribute("data-copy"));
      if (!target) return;
      try {
        await navigator.clipboard.writeText(target.textContent.trim());
        const original = btn.textContent;
        btn.textContent = "Tersalin";
        setTimeout(() => { btn.textContent = original; }, 1400);
      } catch (_) { /* clipboard unavailable */ }
    });
  });

  // Hide file name when nothing chosen is not needed; keep native controls.
})();
