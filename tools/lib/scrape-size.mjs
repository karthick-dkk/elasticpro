/**
 * The scraper's repository-size values: which Measures to keep as sent (`--memory`
 * clusters.<id>.repoSentAt) after a send to Zabbix. Only when Zabbix took every value of the
 * batch: zabbix_sender reports counts, not which value failed, and a host without the
 * "ElasticPro client plan" template rejects the size values; once the template is linked they
 * must go again, with the clock of the Measure they are from.
 */
export function sizesDelivered(result, sizeSent) {
  return result && result.failed === 0 ? sizeSent : [];
}
