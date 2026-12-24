function formatLocalTimes(root) {
  for (const el of root.querySelectorAll('time[datetime]')) {
    const date = new Date(el.dateTime);
    if (!Number.isNaN(date.getTime())) {
      el.title = el.dateTime;
      el.textContent = date.toLocaleString(undefined, { dateStyle: 'medium', timeStyle: 'short' });
    }
  }
}

const panel = document.getElementById('plugin-updates');
if (panel) formatLocalTimes(panel);
panel?.addEventListener('submit', async event => {
  event.preventDefault();
  if (panel.hasAttribute('aria-busy')) return;

  const form = event.target;
  form.closest('dialog')?.close();
  const body = new URLSearchParams(new FormData(form));
  const status = panel.querySelector('[role="status"]');
  panel.setAttribute('aria-busy', 'true');
  const buttons = panel.querySelectorAll('button');
  buttons.forEach(button => button.disabled = true);
  status.textContent = 'Working…';
  try {
    const response = await fetch(form.action, {
      method: 'POST',
      headers: { 'X-Plugin-Panel': '1' },
      body
    });
    if (new URL(response.url).pathname === '/login') {
      status.textContent = 'Session expired. Sign in again to manage plugins.';
      return;
    }
    const page = new DOMParser().parseFromString(await response.text(), 'text/html');
    const updated = page.getElementById('plugin-updates');
    if (!response.ok || !updated) {
      status.textContent = page.querySelector('h1')?.textContent || 'Could not refresh plugin status.';
      const detail = page.querySelector('p')?.textContent;
      if (detail) status.append(' ', detail);
      return;
    }
    panel.replaceChildren(...updated.childNodes);
    formatLocalTimes(panel);
  } catch {
    status.textContent = 'Could not confirm the result. Check for updates again.';
  } finally {
    buttons.forEach(button => button.disabled = false);
    panel.removeAttribute('aria-busy');
  }
});
