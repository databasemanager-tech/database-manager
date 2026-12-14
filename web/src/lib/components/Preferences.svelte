<script lang="ts">
	import { chooseLocale, locale, t } from '#lib/i18n/index.svelte.ts';
	import { accents, appearances, prefs, setAccent, setAppearance, setTimezone } from '#lib/prefs.svelte.ts';
	import { systemZone, zones } from '#lib/zone.ts';
	import Select from './Select.svelte';
	import SplitTitle from './SplitTitle.svelte';

	const languages = [['id', 'Bahasa Indonesia'], ['en', 'English']] as const;
	const swatch = { indigo: '#3b4fd8', emerald: '#0f7a55', rose: '#b8285a', amber: '#8f5200' };
</script>

{#snippet choice(name: string, checked: boolean, label: string, onchange: () => void, color?: string)}
	<label class="btn cursor-pointer has-checked:border-brand has-checked:bg-muted has-focus-visible:outline-2 has-focus-visible:outline-brand">
		<input type="radio" class="sr-only" {name} {checked} {onchange} />
		{#if color}<span class="size-3.5 rounded-full" style:background={color} aria-hidden="true"></span>{/if}
		{label}
		<span class={checked ? 'text-brand' : 'invisible'} aria-hidden="true">✓</span>
	</label>
{/snippet}

<section class="card mb-3" aria-label={t('profile.prefs')}>
	<SplitTitle text={t('profile.prefs')} class="mb-1 font-semibold" />
	<p class="mb-3 text-sm text-dim">{t('profile.prefsHint')}</p>
	<div class="grid gap-4 md:grid-cols-2">
		<fieldset>
			<legend class="mb-1 text-sm font-medium">{t('lang.label')}</legend>
			<div class="flex flex-wrap gap-2">
				{#each languages as [value, label] (value)}{@render choice('lang', locale.current === value, label, () => chooseLocale(value))}{/each}
			</div>
		</fieldset>
		<fieldset>
			<legend class="mb-1 text-sm font-medium">{t('menu.appearance')}</legend>
			<div class="flex flex-wrap gap-2">
				{#each appearances as value (value)}{@render choice('appearance', prefs.appearance === value, t(`theme.${value}`), () => setAppearance(value))}{/each}
			</div>
		</fieldset>
		<fieldset>
			<legend class="mb-1 text-sm font-medium">{t('menu.theme')}</legend>
			<div class="flex flex-wrap gap-2">
				{#each accents as accent (accent)}{@render choice('accent', prefs.accent === accent, t(`accent.${accent}`), () => setAccent(accent), swatch[accent])}{/each}
			</div>
		</fieldset>
		<div>
			<label for="profile-zone" class="mb-1 block text-sm font-medium">{t('settings.timezone')}</label>
			<Select id="profile-zone" value={prefs.timezone} onchange={(e) => setTimezone(e.currentTarget.value)} options={[{ value: '', label: t('settings.timezoneSystem', { zone: systemZone() }) }, ...zones.map((zone) => ({ value: zone, label: zone }))]} />
		</div>
	</div>
</section>
