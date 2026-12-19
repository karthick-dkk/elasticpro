/*
 * Inside Zabbix the theme is Zabbix's. Stamped before the first paint, from what
 * js/core/embed.js stored for this tab — otherwise each Zabbix page load flashed this app's
 * own saved theme first. Only a stored value is read; the mapping lives there.
 *
 * A classic script loaded from the page's <head>, not a module (a module is deferred and
 * the flash would come back), and a file rather than an inline <script>: the core's
 * Content-Security-Policy allows scripts from 'self' only (bin/bridge.rs).
 */
try { var t = new URLSearchParams(location.search).get('embed') === '1' && sessionStorage.getItem('elasticpro.embedTheme'); if (t) document.documentElement.setAttribute('data-theme', t); } catch (e) {}
