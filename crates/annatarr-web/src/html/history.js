const controls = document.querySelector('.history-controls');
if (controls) {
  controls.hidden = false;
  controls.querySelector('[aria-label="Back"]').addEventListener('click', () => history.back());
  controls.querySelector('[aria-label="Forward"]').addEventListener('click', () => history.forward());
}

for (const form of document.querySelectorAll('form.monitor-form')) {
  form.addEventListener('submit', async (event) => {
    event.preventDefault();
    const button = form.querySelector('.monitor-toggle');
    const input = form.querySelector('input[name="monitored"]');
    if (!button || !input) return;

    const payload = new URLSearchParams(new FormData(form));
    const prevPressed = button.getAttribute('aria-pressed') === 'true';
    const nextMonitored = input.value === 'true';

    const applyState = (monitored) => {
      button.setAttribute('aria-pressed', monitored ? 'true' : 'false');
      input.value = monitored ? 'false' : 'true';
      const label = monitored ? 'Monitored — click to pause' : 'Paused — click to monitor';
      button.setAttribute('aria-label', label);
      button.setAttribute('title', label);
      const editorBox = document.querySelector('#editor input#monitored');
      if (editorBox) editorBox.checked = monitored;
    };

    applyState(nextMonitored);
    try {
      const res = await fetch(form.action, {
        method: 'POST',
        body: payload,
        headers: { Accept: 'application/json' },
        credentials: 'same-origin',
      });
      if (!res.ok) applyState(prevPressed);
    } catch {
      applyState(prevPressed);
    }
  });
}
