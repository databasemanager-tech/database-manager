<!-- A tour over the real pages: it opens each one, rings the button to use and stays out of the
     way, so the person can do the step while reading it. -->
<script lang="ts">
	import { goto } from '$app/navigation';
	import { resolve } from '$app/paths';
	import { steps, tour } from '#lib/guide.svelte.ts';
	import { t } from '#lib/i18n/index.svelte.ts';
	import Icon from './Icon.svelte';

	const current = $derived(tour.step === null ? null : steps[tour.step]);
	let card: HTMLDivElement;

	$effect(() => {
		if (!current) {
			if (card.matches(':popover-open')) card.hidePopover();
			return;
		}
		const key = current.key;
		let target: Element | null = null;
		let watcher: MutationObserver | undefined;
		let closed = false;
		// The page's main button, or its title when this role has none. Lists arrive after the
		// page does, so the button may show up a little later.
		const ring = () => {
			const main = document.querySelector('#main');
			const found = main?.querySelector('header .btn-primary') ?? main?.querySelector(key === 'ai' ? '#api-tokens' : 'header h1');
			if (!found || found === target) return;
			target?.removeAttribute('data-tour-target');
			target = found;
			target.setAttribute('data-tour-target', '');
			target.scrollIntoView({ block: 'center' });
		};
		goto(resolve(current.path)).then(() => {
			if (closed) return;
			ring();
			watcher = new MutationObserver(ring);
			watcher.observe(document.querySelector('#main')!, { childList: true, subtree: true });
		});
		if (!card.matches(':popover-open')) card.showPopover();
		card.focus();
		return () => {
			closed = true;
			watcher?.disconnect();
			target?.removeAttribute('data-tour-target');
		};
	});

	const close = () => (tour.step = null);
</script>

<svelte:window onkeydown={(e) => e.key === 'Escape' && current && !document.querySelector('dialog:modal') && close()} />

<div bind:this={card} popover="manual" role="dialog" aria-labelledby="tour-title" tabindex="-1" class="tour-card">
	{#if current && tour.step !== null}
		<div class="mb-2 flex items-center justify-between gap-3">
			<p class="text-xs font-medium text-dim">{t('guide.stepOf', { n: tour.step + 1, total: steps.length })}</p>
			<button type="button" class="btn px-2" aria-label={t('action.close')} onclick={close}><Icon name="close" size={16} /></button>
		</div>
		<progress class="tour-progress" max={steps.length} value={tour.step + 1} aria-hidden="true"></progress>
		<h2 id="tour-title" class="mt-3 flex items-center gap-2 font-semibold"><Icon name={current.icon} size={18} class="text-brand" />{t(`tour.${current.key}.title`)}</h2>
		<p class="mt-1 text-sm">{t(`tour.${current.key}.text`)}</p>
		<div class="mt-4 flex flex-wrap justify-between gap-2">
			<button type="button" class="btn" disabled={tour.step === 0} onclick={() => (tour.step! -= 1)}>{t('action.back')}</button>
			<a class="btn" href={resolve('help')} onclick={close}>{t('guide.open')}</a>
			<button type="button" class="btn btn-primary" onclick={() => (tour.step! < steps.length - 1 ? (tour.step! += 1) : close())}>
				{tour.step < steps.length - 1 ? t('action.next') : t('action.done')}
			</button>
		</div>
	{/if}
</div>
