// Synchronous first-paint theme initializer (CSP-compliant external script, prevents dark-mode FOUC, R2-183)
(function () {
  try {
    var stored = localStorage.getItem('apicloud_theme_v1');
    var dark =
      stored === 'dark' ||
      (stored !== 'light' &&
        window.matchMedia &&
        window.matchMedia('(prefers-color-scheme: dark)').matches);
    if (dark) {
      document.documentElement.classList.add('dark');
    } else {
      document.documentElement.classList.remove('dark');
    }
  } catch (e) {
    // ignore storage errors
  }
})();
