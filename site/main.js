(() => {
  'use strict';

  /* ---------------------------------------------------------
   * 1. Two-state theme toggle (follows modern-web-guidance)
   * --------------------------------------------------------- */
  const metaScheme = document.querySelector('meta[name="color-scheme"]');
  const themeBtn = document.querySelector('[data-theme-toggle]');

  function getSystemScheme() {
    return window.matchMedia('(prefers-color-scheme: dark)').matches ? 'dark' : 'light';
  }

  function getStoredScheme() {
    try {
      const value = localStorage.getItem('color-scheme');
      return value === 'light' || value === 'dark' ? value : null;
    } catch {
      return null;
    }
  }

  function applyScheme(stored) {
    if (metaScheme) {
      metaScheme.content = stored ?? 'light dark';
    }
  }

  if (themeBtn) {
    themeBtn.addEventListener('click', () => {
      const system = getSystemScheme();
      const rendered = getStoredScheme() ?? system;
      const target = rendered === 'dark' ? 'light' : 'dark';

      try {
        if (target === system) {
          localStorage.removeItem('color-scheme');
          applyScheme(null);
        } else {
          localStorage.setItem('color-scheme', target);
          applyScheme(target);
        }
      } catch {
        applyScheme(target === system ? null : target);
      }
    });
  }

  window.addEventListener('storage', (event) => {
    if (event.key === 'color-scheme') {
      applyScheme(getStoredScheme());
    }
  });

  /* ---------------------------------------------------------
   * 2. Copy buttons (Invoker Commands + CommandEvent fallback)
   * --------------------------------------------------------- */
  const timers = new WeakMap();
  let lastMessage = '';

  function report(button, ok) {
    const tip = button.nextElementSibling;
    clearTimeout(timers.get(button));
    button.removeAttribute('data-copied');
    button.removeAttribute('data-failed');

    let message = ok ? 'Copied' : 'Copy failed';
    if (message === lastMessage) message += '\u00A0';
    lastMessage = message;

    if (tip) tip.textContent = '';
    void button.offsetWidth;
    button.setAttribute(ok ? 'data-copied' : 'data-failed', '');
    requestAnimationFrame(() => {
      if (tip) tip.textContent = message;
    });

    timers.set(
      button,
      setTimeout(() => {
        button.removeAttribute('data-copied');
        button.removeAttribute('data-failed');
        if (tip) tip.textContent = '';
      }, 2000),
    );
  }

  async function copy(button, target) {
    const text = target.matches('input, textarea')
      ? target.value
      : target.innerText.trim();
    if (!text) return;

    try {
      await navigator.clipboard.writeText(text);
      report(button, true);
    } catch {
      report(button, false);
    }
  }

  if ('CommandEvent' in window) {
    document.addEventListener(
      'command',
      (event) => {
        if (event.command === '--copy') {
          copy(event.source, event.target);
        }
      },
      true,
    );
  } else {
    document.addEventListener('click', (event) => {
      if (event.defaultPrevented) return;
      const button = event.target.closest('button[command="--copy"]');
      if (!button) return;
      const target = document.getElementById(button.getAttribute('commandfor'));
      if (target) copy(button, target);
    });
  }

  /* ---------------------------------------------------------
   * 3. Interactive Full-Text Search Demo (Pillar #1)
   * --------------------------------------------------------- */
  const SAMPLE_LINES = [
    {
      title: 'MCP Setup',
      file: 'AI\\MCP Setup.md : line 6',
      line: '- [ ] Use --read-only when you only want agents to search notes',
    },
    {
      title: 'Claude Code Config',
      file: 'Work\\claude-notes.md : line 12',
      line: 'notes-mcp.exe --root "D:\\My Notes" --read-only --print-config',
    },
    {
      title: 'CLI Cheatsheet',
      file: 'Reference\\commands.txt : line 19',
      line: 'Pass -McpReadOnly to install.ps1 for read-only agent access',
    },
    {
      title: 'Release checklist',
      file: 'Notes\\Release checklist.md : line 9',
      line: '[x] Compare headphones and speakers before the next build',
    },
    {
      title: 'Studio setup',
      file: 'Notes\\Studio setup.md : line 14',
      line: 'Keep open-back headphones plugged into interface channel 1',
    },
    {
      title: 'Release checklist',
      file: 'Work\\Release checklist.md : line 4',
      line: '[x] Verify SHA-256 checksums in SHA256SUMS.txt before publishing',
    },
    {
      title: 'Privacy Rules',
      file: 'AI\\MCP Setup.md : line 11',
      line: 'Keep personal notes inside Private/ or tag #private so MCP skips them',
    },
  ];

  const searchInput = document.getElementById('search-demo-input');
  const searchResultsEl = document.getElementById('search-demo-results');
  const searchChips = document.querySelectorAll('[data-try-query]');

  function escapeHtml(str) {
    return str
      .replaceAll('&', '&amp;')
      .replaceAll('<', '&lt;')
      .replaceAll('>', '&gt;');
  }

  function highlight(text, query) {
    const safe = escapeHtml(text);
    if (!query) return safe;
    const escaped = query.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
    return safe.replace(new RegExp(`(${escaped})`, 'gi'), '<mark class="match-mark">$1</mark>');
  }

  function renderSearchDemo() {
    if (!searchResultsEl || !searchInput) return;
    const q = searchInput.value.trim();
    const lower = q.toLowerCase();

    const hits = lower
      ? SAMPLE_LINES.filter(
          (item) =>
            item.title.toLowerCase().includes(lower) ||
            item.file.toLowerCase().includes(lower) ||
            item.line.toLowerCase().includes(lower),
        )
      : SAMPLE_LINES.slice(0, 3);

    if (!hits.length) {
      searchResultsEl.innerHTML =
        '<li style="color:var(--ink-muted);font-size:0.84rem;">No matches in sample vault—try "read-only", "headphones", or "SHA-256".</li>';
      return;
    }

    searchResultsEl.innerHTML = hits
      .slice(0, 4)
      .map(
        (hit, i) => `
          <li class="${i === 0 ? 'hit-top' : ''}">
            <div class="hit-head">
              <span>${highlight(hit.title, q)}</span>
              <span class="hit-file">${escapeHtml(hit.file)}</span>
            </div>
            <p class="hit-line">${highlight(hit.line, q)}</p>
          </li>`,
      )
      .join('');
  }

  if (searchInput) {
    searchInput.addEventListener('input', renderSearchDemo);
  }

  searchChips.forEach((chip) => {
    chip.addEventListener('click', () => {
      if (!searchInput) return;
      searchInput.value = chip.dataset.tryQuery ?? '';
      renderSearchDemo();
    });
  });

  /* ---------------------------------------------------------
   * 4. Interactive Simple Task List Sync Demo (Pillar #2)
   * --------------------------------------------------------- */
  const taskDemoCheckboxes = document.querySelectorAll('[data-task-demo]');
  const taskDemoRaw = document.getElementById('task-demo-raw');

  function updateTaskDemoRaw() {
    if (!taskDemoRaw) return;
    const lines = Array.from(taskDemoCheckboxes).map((cb) => {
      const mark = cb.checked ? 'x' : ' ';
      return `- [${mark}] ${cb.dataset.taskLabel}`;
    });
    taskDemoRaw.textContent = `# Today\n\n${lines.join('\n')}`;
  }

  taskDemoCheckboxes.forEach((cb) => {
    cb.addEventListener('change', updateTaskDemoRaw);
  });
  if (taskDemoCheckboxes.length) {
    updateTaskDemoRaw();
  }

  /* ---------------------------------------------------------
   * 5. Latest GitHub Release metadata (progressive enhancement)
   * --------------------------------------------------------- */
  const setupLink = document.getElementById('download-setup');
  const portableLink = document.getElementById('download-portable');
  const versionBadge = document.getElementById('release-version');

  if (setupLink) {
    fetch('https://api.github.com/repos/WinThiha/gpui-notes/releases/latest', {
      headers: { Accept: 'application/vnd.github+json' },
    })
      .then((res) => (res.ok ? res.json() : null))
      .then((release) => {
        if (!release || !Array.isArray(release.assets)) return;
        const setup = release.assets.find((a) => a.name === 'Notes-Setup.exe');
        const portable = release.assets.find((a) => a.name === 'notes.exe');

        if (setup && setup.browser_download_url) {
          setupLink.href = setup.browser_download_url;
        }
        if (portable && portable.browser_download_url && portableLink) {
          portableLink.href = portable.browser_download_url;
        }
        if (release.tag_name && versionBadge) {
          versionBadge.textContent = `Beta ${release.tag_name}`;
        }
      })
      .catch(() => {
        // Silent fallback to /releases/latest links already in HTML
      });
  }
})();
