/**
 * Provider filter for the Settings providers section (upstream v1.1.38).
 *
 * Behaviour, from upstream: a search box filters providers by name or id, with a clear button,
 * a "Connected only" chip, a shown/total count, and a no-match notice. This module is only the
 * pure filter so the Settings section can use it without the full Settings rewrite; the search
 * box, chip, count and notice live in the Settings providers section (see `gui-notes.md`).
 */

export interface FilterableProvider {
  id: string;
  name: string;
  connected: boolean;
}

export interface ProviderFilterResult {
  shown: FilterableProvider[];
  total: number;
}

export function filterProviders(
  providers: readonly FilterableProvider[],
  query: string,
  connectedOnly: boolean,
): ProviderFilterResult {
  const needle = query.trim().toLowerCase();
  const shown = providers.filter(provider => {
    if (connectedOnly && !provider.connected) return false;
    if (!needle) return true;
    return (
      provider.name.toLowerCase().includes(needle) || provider.id.toLowerCase().includes(needle)
    );
  });
  return { shown, total: providers.length };
}
