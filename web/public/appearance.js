// Restore an override before first paint, even while the studio bundle loads.
try {
  const saved = localStorage.getItem('lumi-appearance')
  if (saved === 'light' || saved === 'dark') document.documentElement.dataset.theme = saved
} catch {
  // Storage can be blocked. The browser will use the system setting.
}
