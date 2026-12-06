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

const latestLink = document.querySelector('#latest-release-link');
const releaseApi = 'https://api.github.com/repos/cleissonbarbosa/FerrousDB/releases';

async function fetchLatestRelease() {
  if (!latestLink || typeof fetch !== 'function') return;
  const headers = { Accept: 'application/vnd.github+json' };
  const controller = typeof AbortController === 'function' ? new AbortController() : null;
  const timer = controller ? setTimeout(() => controller.abort(), 5000) : null;
  const options = controller ? { headers, signal: controller.signal } : { headers };

  try {
    let response = await fetch(`${releaseApi}/latest`, options);
    let release = response.ok ? await response.json() : null;

    if (!release && response.status === 404) {
      response = await fetch(`${releaseApi}?per_page=1`, options);
      if (response.ok) {
        const list = await response.json();
        release = Array.isArray(list) ? list[0] : null;
      }
    }

    if (release?.tag_name && typeof release.tag_name === 'string') {
      latestLink.textContent = release.tag_name;
      if (typeof release.html_url === 'string' && release.html_url.startsWith('https://github.com/')) {
        latestLink.href = release.html_url;
      }
    }
  } catch {
    // Keep the build-time fallback version and /releases/latest link.
  } finally {
    if (timer) clearTimeout(timer);
  }
}

fetchLatestRelease();
