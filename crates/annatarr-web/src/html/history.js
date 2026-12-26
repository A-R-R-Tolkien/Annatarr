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

document.addEventListener('click', (event) => {
  for (const menu of document.querySelectorAll('details.lib-menu[open]')) {
    if (!menu.contains(event.target)) menu.open = false;
  }
});
document.addEventListener('keydown', (event) => {
  if (event.key !== 'Escape') return;
  for (const menu of document.querySelectorAll('details.lib-menu[open]')) {
    menu.open = false;
  }
});

const libraryGrid = document.querySelector('.collection[data-library-grid]');
if (libraryGrid) {
  const storageKey = `annatarr.display.${libraryGrid.dataset.libraryGrid}`;
  const defaults = {
    size: 'md',
    bar: 'slim',
    title: true,
    year: true,
    ratings: false,
    quality: false,
    size_text: false,
    release: false,
    studio: false,
    monitored: false,
  };
  let prefs = { ...defaults };
  try {
    const saved = JSON.parse(localStorage.getItem(storageKey) || 'null');
    if (saved && typeof saved === 'object') prefs = { ...defaults, ...saved };
  } catch {
    // ignore storage errors
  }

  const keyForOpt = (opt) => (opt === 'size' ? 'size_text' : opt);

  const applyPrefs = () => {
    libraryGrid.classList.remove('opt-size-sm', 'opt-size-md', 'opt-size-lg');
    libraryGrid.classList.add(`opt-size-${prefs.size || 'md'}`);
    libraryGrid.classList.remove('opt-bar-slim', 'opt-bar-detailed', 'opt-bar-off');
    libraryGrid.classList.add(`opt-bar-${prefs.bar || 'slim'}`);
    libraryGrid.classList.toggle('opt-hide-title', !prefs.title);
    libraryGrid.classList.toggle('opt-hide-year', !prefs.year);
    libraryGrid.classList.toggle('opt-show-ratings', !!prefs.ratings);
    libraryGrid.classList.toggle('opt-show-quality', !!prefs.quality);
    libraryGrid.classList.toggle('opt-show-size', !!prefs.size_text);
    libraryGrid.classList.toggle('opt-show-release', !!prefs.release);
    libraryGrid.classList.toggle('opt-show-studio', !!prefs.studio);
    libraryGrid.classList.toggle('opt-show-monitored', !!prefs.monitored);
  };

  const savePrefs = () => {
    try {
      localStorage.setItem(storageKey, JSON.stringify(prefs));
    } catch {
      // ignore storage errors
    }
  };

  applyPrefs();

  const dialog = document.getElementById('display-options');
  if (dialog) {
    for (const radio of dialog.querySelectorAll('input[name="poster_size"]')) {
      radio.checked = radio.value === prefs.size;
      radio.addEventListener('change', () => {
        if (!radio.checked) return;
        prefs.size = radio.value;
        applyPrefs();
        savePrefs();
      });
    }
    for (const radio of dialog.querySelectorAll('input[name="status_bar"]')) {
      radio.checked = radio.value === prefs.bar;
      radio.addEventListener('change', () => {
        if (!radio.checked) return;
        prefs.bar = radio.value;
        applyPrefs();
        savePrefs();
      });
    }
    for (const box of dialog.querySelectorAll('input[data-display-opt]')) {
      const key = keyForOpt(box.dataset.displayOpt);
      box.checked = !!prefs[key];
      box.addEventListener('change', () => {
        prefs[key] = box.checked;
        applyPrefs();
        savePrefs();
      });
    }
  }
}
