<script lang="ts" module>
	import {
		siElasticsearch, siGithub, siGoogledrive, siMariadb, siMattermost, siMinio, siMongodb,
		siMysql, siOpensearch, siPostgresql, siRedis, siSqlite, siTelegram
	} from 'simple-icons';

	// Logos: simple-icons (CC0). Marks belong to their owners. Samba/SFTP/FTP have none, so they get a text badge.
	const logos = {
		postgresql: siPostgresql, mysql: siMysql, mariadb: siMariadb, mongodb: siMongodb, sqlite: siSqlite,
		redis: siRedis, opensearch: siOpensearch, elasticsearch: siElasticsearch,
		'S3 / MinIO': siMinio, GitHub: siGithub, 'Google Drive': siGoogledrive, Telegram: siTelegram, Mattermost: siMattermost
	};
	// Google's sign-in guidelines require its own four colours, which one-colour logo sets lack.
	const google = [
		['#EA4335', 'M24 9.500c3.540 0 6.710 1.220 9.210 3.600l6.850-6.850C35.900 2.380 30.470 0 24 0 14.620 0 6.510 5.380 2.560 13.220l7.980 6.190C12.430 13.720 17.740 9.500 24 9.500z'],
		['#4285F4', 'M46.980 24.550c0-1.570-.15-3.090-.38-4.550H24v9.020h12.940c-.58 2.960-2.260 5.480-4.780 7.180l7.730 6c4.510-4.180 7.090-10.360 7.090-17.650z'],
		['#FBBC05', 'M10.530 28.590c-.48-1.450-.76-2.990-.76-4.590s.27-3.140.76-4.590l-7.980-6.190C.92 16.460 0 20.120 0 24c0 3.880.92 7.540 2.560 10.780l7.970-6.190z'],
		['#34A853', 'M24 48c6.480 0 11.930-2.130 15.890-5.810l-7.730-6c-2.150 1.450-4.920 2.300-8.160 2.300-6.260 0-11.570-4.220-13.470-9.910l-7.980 6.190C6.510 42.620 14.620 48 24 48z'],
	];
	const badges: Record<string, string> = { Slack: 'SLK', Webhook: '{ }', Email: '@', Samba: 'SMB', 'SFTP / SSH': 'SSH', 'FTP / FTPS': 'FTP' };
</script>

<script lang="ts">
	let { name, size = 20 }: { name: string; size?: number } = $props();
	const logo = $derived(logos[name as keyof typeof logos]);
</script>

<!-- Fixed light tile keeps dark brand colors readable in dark mode. -->
<span class="inline-grid shrink-0 place-items-center rounded-md border border-line bg-white" style:width="{size + 8}px" style:height="{size + 8}px" aria-hidden="true">
	{#if name === 'Google'}
		<svg width={size} height={size} viewBox="0 0 48 48">{#each google as [fill, d] (fill)}<path {fill} {d} />{/each}</svg>
	{:else if logo}
		<svg width={size} height={size} viewBox="0 0 24 24" fill="#{logo.hex}"><path d={logo.path} /></svg>
	{:else}
		<span class="font-bold text-slate-700" style:font-size="{size * 0.45}px">{badges[name] ?? '?'}</span>
	{/if}
</span>
