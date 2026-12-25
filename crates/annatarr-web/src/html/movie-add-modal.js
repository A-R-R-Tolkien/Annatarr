function getMovieAddDialog() {
  let dialog = document.getElementById('movie-add-dialog');
  if (dialog) return dialog;

  dialog = document.createElement('dialog');
  dialog.id = 'movie-add-dialog';
  dialog.className = 'movie-add-dialog';
  dialog.setAttribute('aria-labelledby', 'movie-add-title');

  dialog.addEventListener('click', event => {
    if (event.target === dialog || event.target.closest('.dialog-close')) {
      dialog.close();
    }
  });

  dialog.addEventListener('change', event => {
    const select = event.target;
    if (!select || select.id !== 'add-movie-library') return;
    const hint = dialog.querySelector('#add-movie-folder-hint');
    if (!hint) return;
    const selected = select.selectedOptions?.[0];
    const folder = selected?.dataset.folder || '';
    const subfolder = select.dataset.subfolder || '';
    hint.textContent = '';
    if (folder) {
      const code = document.createElement('code');
      code.textContent = subfolder ? `${folder}/${subfolder}` : folder;
      if (subfolder) {
        hint.append(code, ' subfolder will be created automatically');
      } else {
        hint.append('Root folder: ', code);
      }
    } else {
      hint.textContent = 'No root folder configured for this library yet';
    }
  });

  document.body.append(dialog);
  return dialog;
}

function renderDialogState(dialog, heading, message) {
  const wrapper = document.createElement('div');
  wrapper.className = 'movie-add-modal-content';

  const bar = document.createElement('div');
  bar.className = 'dialog-bar';
  const title = document.createElement('h2');
  title.id = 'movie-add-title';
  title.textContent = heading;
  const close = document.createElement('button');
  close.type = 'button';
  close.className = 'dialog-close';
  close.setAttribute('aria-label', 'Close');
  close.textContent = '×';
  bar.append(title, close);

  const body = document.createElement('div');
  body.className = 'dialog-body';
  const text = document.createElement('p');
  text.textContent = message;
  body.append(text);

  wrapper.append(bar, body);
  dialog.replaceChildren(wrapper);
}

document.addEventListener('submit', async event => {
  const form = event.target;
  if (!(form instanceof HTMLFormElement) || !form.matches('form.movie-preview-form')) return;

  event.preventDefault();
  const dialog = getMovieAddDialog();
  const submitter = event.submitter instanceof HTMLElement ? event.submitter : undefined;
  const formData = new FormData(form, submitter);
  if (submitter instanceof HTMLButtonElement && submitter.name && !formData.has(submitter.name)) {
    formData.append(submitter.name, submitter.value);
  }
  const body = new URLSearchParams(formData);
  const heading = form.dataset.movieTitle || 'Add movie';

  renderDialogState(dialog, heading, 'Loading movie preview…');
  if (!dialog.open) dialog.showModal();

  try {
    const response = await fetch(form.action, {
      method: 'POST',
      headers: { 'X-Movie-Modal': '1' },
      body
    });
    if (new URL(response.url).pathname === '/login') {
      renderDialogState(dialog, 'Session expired', 'Sign in again to add movies.');
      return;
    }
    const page = new DOMParser().parseFromString(await response.text(), 'text/html');
    const content = page.querySelector('.movie-add-modal-content');
    if (content) {
      dialog.replaceChildren(content);
      return;
    }
    const errTitle = page.querySelector('h1')?.textContent || 'Could not load movie preview.';
    const errDetail = page.querySelector('p')?.textContent || '';
    renderDialogState(dialog, errTitle, errDetail || 'Please try again.');
  } catch {
    renderDialogState(dialog, heading, 'Could not load movie preview. Please try again.');
  }
});
