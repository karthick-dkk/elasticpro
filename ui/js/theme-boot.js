/*
 * Stamped before the first paint, so nothing is drawn one way and then another:
 *
 *  - Where the page menu sits (0.3.114: a static menu, down the left; across the top only inside
 *    Zabbix, the frame js/core/embed.js readLaunch recognises by `embed=1`). Decided here once,
 *    from the address, and never changed while the page is open (app.js menuOnTop says the same).
 *  - Inside Zabbix the theme is Zabbix's: from what js/core/embed.js stored for this tab —
 *    otherwise each Zabbix page load flashed this app's own saved theme first. Only a stored value
 *    is read; the mapping lives there.
 *
 * A classic script loaded from the page's <head>, not a module (a module is deferred and
 * the flash would come back), and a file rather than an inline <script>: the core's
 * Content-Security-Policy allows scripts from 'self' only (bin/bridge.rs).
 */
try {
  var embed = new URLSearchParams(location.search).get('embed') === '1';
  document.documentElement.setAttribute('data-menu', embed ? 'top' : 'left');
  var t = embed && sessionStorage.getItem('elasticpro.embedTheme');
  if (t) document.documentElement.setAttribute('data-theme', t);
} catch (e) {}
