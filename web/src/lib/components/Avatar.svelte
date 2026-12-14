<script lang="ts">
	let { name, size = 32, src = null }: { name: string; size?: number; src?: string | null } = $props();
	const initials = $derived(name.split(/\s+/).filter(Boolean).slice(0, 2).map((w) => w[0].toUpperCase()).join(''));
</script>

{#if src}
	<img {src} alt="" class="shrink-0 rounded-full object-cover" width={size} height={size} style:width="{size}px" style:height="{size}px" />
{:else}
	<span class="inline-grid shrink-0 place-items-center rounded-full bg-muted font-semibold text-dim" style:width="{size}px" style:height="{size}px" style:font-size="{size * 0.38}px" aria-hidden="true">{initials}</span>
{/if}
