<script lang="ts">
	import { t } from '#lib/i18n/index.svelte.ts';
	import Avatar from './Avatar.svelte';
	import Modal from './Modal.svelte';

	/** The side of the square that is kept, in pixels. */
	const SIDE = 256;
	const STEP = 8;

	// `value` is what the avatar shows: a data: URL, or null for initials.
	let { name, value, onchange }: { name: string; value: string | null; onchange: (next: string | null) => void } = $props();
	const id = $props.id();
	let input: HTMLInputElement;
	let canvas = $state<HTMLCanvasElement>();
	let modal: Modal;
	let image: ImageBitmap | undefined;
	let zoom = $state(1);
	let x = 0;
	let y = 0;
	let held: { x: number; y: number } | undefined;
	let error = $state('');

	function draw() {
		const context = canvas?.getContext('2d');
		if (!context || !image) return;
		const scale = (SIDE / Math.min(image.width, image.height)) * zoom;
		const width = image.width * scale;
		const height = image.height * scale;
		// The picture always covers the square.
		x = Math.min(Math.max(x, (SIDE - width) / 2), (width - SIDE) / 2);
		y = Math.min(Math.max(y, (SIDE - height) / 2), (height - SIDE) / 2);
		// JPEG has no transparency: white behind a see-through PNG.
		context.fillStyle = '#fff';
		context.fillRect(0, 0, SIDE, SIDE);
		context.drawImage(image, (SIDE - width) / 2 + x, (SIDE - height) / 2 + y, width, height);
	}

	async function pick() {
		const file = input.files?.[0];
		input.value = '';
		error = '';
		if (!file) return;
		try {
			if (!['image/png', 'image/jpeg', 'image/webp'].includes(file.type) || file.size > 10 * 1024 * 1024) throw new Error();
			image?.close();
			image = await createImageBitmap(file);
		} catch {
			error = t('error.avatar');
			return;
		}
		zoom = 1;
		x = y = 0;
		modal.open();
		draw();
	}

	function move(dx: number, dy: number) {
		x += dx;
		y += dy;
		draw();
	}

	function drag(event: PointerEvent & { currentTarget: HTMLElement }) {
		if (!held) return;
		const ratio = SIDE / event.currentTarget.clientWidth;
		move((event.clientX - held.x) * ratio, (event.clientY - held.y) * ratio);
		held = { x: event.clientX, y: event.clientY };
	}

	const arrows: Record<string, [number, number]> = { ArrowLeft: [-STEP, 0], ArrowRight: [STEP, 0], ArrowUp: [0, -STEP], ArrowDown: [0, STEP] };
	function keys(event: KeyboardEvent) {
		const by = arrows[event.key];
		if (!by) return;
		event.preventDefault();
		move(...by);
	}
</script>

<div class="flex flex-wrap items-center gap-4">
	<Avatar {name} src={value} size={88} />
	<div class="min-w-0">
		<div class="flex flex-wrap gap-2">
			<button type="button" class="btn" onclick={() => input.click()}>{t('profile.photoChoose')}</button>
			{#if value}<button type="button" class="btn btn-danger" onclick={() => onchange(null)}>{t('profile.photoRemove')}</button>{/if}
		</div>
		<p class="mt-1 text-xs text-dim">{t('profile.photoHelp')}</p>
		<p class="text-sm text-bad empty:hidden" role="alert">{error}</p>
	</div>
	<input bind:this={input} type="file" class="sr-only" tabindex="-1" aria-hidden="true" accept="image/png,image/jpeg,image/webp" onchange={pick} />
</div>

<Modal bind:this={modal} title={t('profile.crop')}>
	{#snippet children(close)}
		<!-- svelte-ignore a11y_no_noninteractive_tabindex, a11y_no_noninteractive_element_interactions (the picture is moved by arrow keys too) -->
		<canvas
			bind:this={canvas}
			width={SIDE}
			height={SIDE}
			class="mx-auto aspect-square w-64 max-w-full cursor-move touch-none rounded-full border border-line"
			tabindex="0"
			aria-label={t('profile.cropHint')}
			onpointerdown={(e) => { e.currentTarget.setPointerCapture(e.pointerId); held = { x: e.clientX, y: e.clientY }; }}
			onpointermove={drag}
			onpointerup={() => (held = undefined)}
			onpointercancel={() => (held = undefined)}
			onkeydown={keys}
		></canvas>
		<p class="mt-2 text-center text-xs text-dim">{t('profile.cropHint')}</p>
		<label for="{id}-zoom" class="mt-3 mb-1 block text-sm font-medium">{t('profile.zoom')}</label>
		<input id="{id}-zoom" type="range" class="w-full accent-brand" min="1" max="4" step="0.05" bind:value={zoom} oninput={draw} />
		<div class="mt-5 flex justify-end gap-2">
			<button type="button" class="btn" onclick={close}>{t('action.cancel')}</button>
			<button type="button" class="btn btn-primary" onclick={() => { onchange(canvas!.toDataURL('image/jpeg', 0.85)); close(); }}>{t('profile.photoUse')}</button>
		</div>
	{/snippet}
</Modal>
