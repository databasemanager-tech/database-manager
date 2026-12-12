<script lang="ts">
	/** The KeepProven mark without a tile; its colours follow the page's color-scheme. */
	let { size = 32, ...rest }: { size?: number; class?: string; x?: number; y?: number } = $props();
	const id = $props.id();
</script>

<svg width={size} height={size} viewBox="672 498 596 616" aria-hidden="true" {...rest}>
	<linearGradient {id} gradientUnits="userSpaceOnUse" x1="800" y1="1090" x2="1130" y2="560">
		<stop class="from" offset="0" />
		<stop class="to" offset="1" />
	</linearGradient>
	<g fill="url(#{id})">
		<path d="M841 690V628c0-69 56-125 125-125s124 56 124 125v62h-41v-62c0-46-37-83-83-83s-83 37-83 83v62z"/>
		<path d="M769 696c26-2 51-6 72-11l42-13c29-11 57-25 83-44 26 19 54 33 83 44l41 13c22 5 48 9 73 11 4 44 5 84 2 128l-37 36c5-40 8-90 5-135-63-8-118-28-167-58-49 30-104 50-167 58-3 55-1 105 9 155 10 45 24 75 47 107l-37 6c-18-25-31-53-39-88-13-55-16-130-10-209z"/>
		<path d="M862 1045l39-11c19 16 41 29 65 40 39-18 74-44 102-75 12 9 24 5 32-3l29-30c-34 69-89 112-163 143-38-16-74-38-104-64z"/>
		<ellipse cx="966" cy="771" rx="103" ry="35"/>
		<path d="M863 792c17 18 57 28 103 28s86-10 103-28v34c0 19-46 35-103 35s-103-16-103-35z"/>
		<path d="M863 847c17 18 57 28 103 28s86-10 103-28v35l-4 9c-13-14-20-21-33-14l-32 31-4 7-30 1c-57 0-103-16-103-35z"/>
		<path d="M863 902c17 18 57 28 103 28l31-2 23 24-112-12 12 28c-35-6-57-18-57-31z"/>
		<path d="M751 828c-41 40-70 84-70 127 0 50 44 80 114 80 50 0 105-13 154-35l9 23 44-58-72-8 9 21c-49 20-99 32-144 32-55 0-89-20-89-55 0-30 19-62 48-93z"/>
	</g>
	<path class="turn" d="M1107 611c83-11 144 19 144 80 0 19-5 36-13 50l21 13-64 35 1-72 20 12c6-13 10-27 10-38 0-41-46-64-118-55z"/>
	<path class="ok" d="M1012 919l28-28 41 38 114-111 29 29-143 142z"/>
</svg>

<style>
	.from {
		stop-color: light-dark(#17264f, #7d9bff);
	}
	.to {
		stop-color: light-dark(#2560e6, #c3d2ff);
	}
	.turn {
		fill: light-dark(#06b0d3, #2fd4ee);
	}
	.ok {
		fill: light-dark(#17b583, #3ddc9f);
	}
</style>
