<script lang="ts">
	import { onMount } from 'svelte';
	import { resolve } from '$app/paths';
	import { request } from '#lib/api/http.ts';
	import Icon from '#lib/components/Icon.svelte';
	import PageHeader from '#lib/components/PageHeader.svelte';
	import SplitTitle from '#lib/components/SplitTitle.svelte';
	import { live } from '#lib/events.ts';
	import { steps, tour } from '#lib/guide.svelte.ts';
	import { locale, t } from '#lib/i18n/index.svelte.ts';

	type StepKey = (typeof steps)[number]['key'];

	/** The steps this team has already done, as far as its own data says. */
	let done = $state<Partial<Record<StepKey, boolean>>>({});
	const counted = { agent: '/agents', database: '/database-servers', destination: '/destinations', backup: '/backups', monitor: '/jobs', restore: '/snapshots' } as const;
	const countable = Object.keys(counted).length;
	const finished = $derived(Object.values(done).filter(Boolean).length);
	const next = $derived(Math.max(0, steps.findIndex((s) => s.key in counted && !done[s.key])));

	async function load() {
		for (const [key, path] of Object.entries(counted)) {
			// A list this role may not read just stays unticked.
			const found = await request<unknown[] | { items: unknown[] }>('GET', path).catch(() => []);
			done[key as StepKey] = (Array.isArray(found) ? found : found.items).length > 0;
		}
	}
	onMount(() => {
		load();
		return live(['agents', 'database_servers', 'destinations', 'backup_configs', 'jobs', 'snapshots'], load);
	});

	const faq = ['offline', 'password', 'restore', 'e2ee'] as const;
</script>

<PageHeader title={t('menu.docs')} description={t('guide.desc')}>
	{#snippet actions()}<button type="button" class="btn btn-primary" onclick={() => (tour.step = next)}><Icon name="map" size={16} />{t('menu.tour')}</button>{/snippet}
</PageHeader>

<section class="card mb-3" aria-labelledby="progress">
	<h2 id="progress" class="font-semibold">{t('guide.progress', { n: finished, total: countable })}</h2>
	<progress class="tour-progress mt-2" max={countable} value={finished} aria-labelledby="progress"></progress>
	<nav aria-label={t('guide.contents')} class="mt-3">
		<ol class="grid gap-1 sm:grid-cols-2 lg:grid-cols-4">
			{#each steps as step, i (step.key)}
				<li>
					<a class="menu-item w-full" href="#{step.key}">
						<Icon name={done[step.key] ? 'check' : step.icon} size={16} class={done[step.key] ? 'text-ok' : 'text-dim'} />
						<span>{i + 1}. {t(`tour.${step.key}.title`)}</span>
						{#if done[step.key]}<span class="sr-only">({t('guide.done')})</span>{/if}
					</a>
				</li>
			{/each}
		</ol>
	</nav>
</section>

<ol class="space-y-3">
	{#each steps as step, i (step.key)}
		<li id={step.key} class="card scroll-mt-20">
			<div class="grid gap-4 {step.shot ? 'xl:grid-cols-[minmax(0,1fr)_minmax(0,1.2fr)]' : ''}">
				<div>
					<h2><SplitTitle text="{i + 1}. {t(`tour.${step.key}.title`)}" class="text-lg font-semibold" /></h2>
					{#if done[step.key]}<p class="mt-1 flex items-center gap-1 text-sm text-ok"><Icon name="check" size={14} />{t('guide.done')}</p>{/if}
					<p class="mt-2 text-sm">{t(`tour.${step.key}.text`)}</p>
					<ol class="mt-3 list-decimal space-y-1 ps-5 text-sm">
						{#each t(`guide.${step.key}.how`).split('\n') as line (line)}<li>{line}</li>{/each}
					</ol>
					<p class="mt-3 flex gap-2 rounded-lg bg-muted p-3 text-sm"><Icon name="alert" size={16} class="mt-0.5 shrink-0 text-brand" />{t(`guide.${step.key}.tip`)}</p>
					<div class="mt-3 flex flex-wrap gap-2">
						<a class="btn" href={resolve(step.path)}>{t('guide.openPage')}<Icon name="chevron" size={14} /></a>
						<button type="button" class="btn" onclick={() => (tour.step = i)}><Icon name="map" size={14} />{t('guide.showMe')}</button>
					</div>
				</div>
				{#if step.shot}
					{@const src = `/guide/${step.key}-${locale.current}.webp`}
					<figure>
						<a href={src} target="_blank" rel="noopener" class="block overflow-hidden rounded-lg border border-line">
							<img {src} alt={t(`guide.${step.key}.alt`)} width="1280" height="800" loading="lazy" decoding="async" class="h-auto w-full" />
						</a>
						<figcaption class="mt-1 text-xs text-dim">{t('guide.zoom')}</figcaption>
					</figure>
				{/if}
			</div>
		</li>
	{/each}
</ol>

<section class="card mt-3" aria-labelledby="faq">
	<h2 id="faq"><SplitTitle text={t('guide.faq')} class="mb-2 font-semibold" /></h2>
	{#each faq as key (key)}
		<details class="border-t border-line py-2 first-of-type:border-0">
			<summary class="cursor-pointer text-sm font-medium">{t(`guide.faq.${key}.q`)}</summary>
			<p class="mt-2 text-sm text-dim">{t(`guide.faq.${key}.a`)}</p>
		</details>
	{/each}
</section>
