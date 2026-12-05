const feedback = document.querySelector('#copy-status');

if (navigator.clipboard) {
  for (const button of document.querySelectorAll('.copy-command')) {
    const command = button.closest('.install-command').querySelector('code');
    let resetLabel;

    button.hidden = false;
    button.addEventListener('click', async () => {
      clearTimeout(resetLabel);
      feedback.textContent = '';
      try {
        await navigator.clipboard.writeText(command.textContent.trim());
        button.textContent = 'Copied';
        feedback.textContent = 'Command copied.';
      } catch {
        const range = document.createRange();
        range.selectNodeContents(command);
        const selection = window.getSelection();
        selection.removeAllRanges();
        selection.addRange(range);
        button.textContent = 'Selected';
        feedback.textContent = 'Command selected for manual copying.';
      }
      resetLabel = setTimeout(() => { button.textContent = 'Copy'; }, 1800);
    });
  }
}

function revealBuildInstructions() {
  if (window.location.hash === '#c-library') {
    document.querySelector('#c-library').open = true;
  }
}

window.addEventListener('hashchange', revealBuildInstructions);
revealBuildInstructions();
