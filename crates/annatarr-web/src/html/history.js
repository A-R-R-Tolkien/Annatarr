const controls = document.querySelector('.history-controls');
controls.hidden = false;
controls.querySelector('[aria-label="Back"]').addEventListener('click', () => history.back());
controls.querySelector('[aria-label="Forward"]').addEventListener('click', () => history.forward());
