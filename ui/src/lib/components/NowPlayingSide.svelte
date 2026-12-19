<script lang="ts">
	// The Now playing side panel: a docked column on the right with the song that's playing, a card
	// about its artist and the next song in the queue. Toggled from the player bar; the rest of the
	// window just gets narrower while it's open. Hidden while the full player view is open, which
	// shows all of this already.
	import { goto } from '$app/navigation';
	import { HugeiconsIcon } from '@hugeicons/svelte';
	import { Cancel01Icon, ThumbsUpIcon, MusicNote01Icon } from '@hugeicons/core-free-icons';
	import * as api from '$lib/api';
	import type { ArtistPage } from '$lib/api';
	import { thumb } from '$lib/thumb';
	import { getCached, putCached } from '$lib/pagecache';
	import { playback, ratingOf, toggleRating, toast } from '$lib/player.svelte';

	let { onClose }: { onClose: () => void } = $props();

	const now = $derived(playback.now);
	const q = $derived(playback.queue);
	const current = $derived(q.items[q.currentIndex]);
	const next = $derived(q.items[q.currentIndex + 1]);
	const liked = $derived(current ? ratingOf(current) === 'like' : false);
	const artistId = $derived(now?.artistId ?? now?.artistRuns?.find((r) => r.id)?.id);

	// The artist card, read through the same cache as the artist page, so opening one after the
	// other costs one request.
	let artist = $state<ArtistPage | null>(null);
	let bioOpen = $state(false);
	$effect(() => {
		const id = artistId;
		artist = null;
		bioOpen = false;
		if (!id || (now && api.isLocalId(now.videoId))) return;
		const hit = getCached<ArtistPage>(`artist:${id}`);
		if (hit) {
			artist = hit;
			return;
		}
		api
			.getArtist(id)
			.then((page) => {
				putCached(`artist:${id}`, page);
				if (id === artistId) artist = page;
			})
			.catch(() => {}); // offline, or a channel with no page: the card just doesn't show
	});

	async function toggleSubscribe() {
		const a = artist;
		if (!a) return;
		const want = !a.subscribed;
		artist = { ...a, subscribed: want };
		try {
			await api.subscribe(a.channelId, want);
			putCached(`artist:${a.channelId}`, { ...a, subscribed: want });
		} catch (e) {
			if (artist?.channelId === a.channelId) artist = { ...a, subscribed: !want };
			toast.error(String(e));
		}
	}

	const audience = $derived(artist?.monthlyListeners ?? artist?.subscribers);
</script>

<aside
	class="hidden w-80 shrink-0 flex-col gap-4 overflow-y-auto border-l bg-card/40 p-4 lg:flex"
	aria-label="Now playing"
>
	{#if now}
		<div class="flex items-center justify-between gap-2">
			<span class="truncate font-semibold">{now.title}</span>
			<button
				class="rounded-full p-1 text-muted-foreground hover:bg-accent/10 hover:text-foreground"
				onclick={onClose}
				aria-label="Close Now playing panel"
			>
				<HugeiconsIcon icon={Cancel01Icon} class="h-4 w-4" />
			</button>
		</div>

		{#if now.thumbnail}
			<img
				src={thumb(now.thumbnail, 600)}
				alt=""
				class="aspect-square w-full rounded-xl object-cover shadow-lg"
			/>
		{:else}
			<div class="flex aspect-square w-full items-center justify-center rounded-xl bg-primary/10 text-primary">
				<HugeiconsIcon icon={MusicNote01Icon} class="h-12 w-12" />
			</div>
		{/if}

		<div class="flex items-start justify-between gap-2">
			<div class="min-w-0">
				<div class="truncate text-lg font-bold">{now.title}</div>
				{#if artistId}
					<button
						class="truncate text-left text-sm text-muted-foreground hover:text-foreground hover:underline"
						onclick={() => goto(`/artist/${encodeURIComponent(artistId!)}`)}
					>
						{now.artists}
					</button>
				{:else}
					<div class="truncate text-sm text-muted-foreground">{now.artists}</div>
				{/if}
			</div>
			{#if current && !api.isLocalId(now.videoId)}
				<button
					class="shrink-0 rounded-full p-1.5 hover:bg-accent/10 {liked ? 'text-primary' : 'text-muted-foreground'}"
					onclick={() => toggleRating(current, 'like')}
					aria-label={liked ? 'Remove from liked songs' : 'Save to liked songs'}
				>
					<HugeiconsIcon icon={ThumbsUpIcon} class="h-5 w-5 {liked ? 'fill-current' : ''}" />
				</button>
			{/if}
		</div>

		{#if artist}
			<div class="overflow-hidden rounded-xl border bg-card">
				<button
					class="relative block h-36 w-full text-left"
					onclick={() => goto(`/artist/${encodeURIComponent(artist!.channelId)}`)}
				>
					{#if artist.thumbnail || artist.avatar}
						<img
							src={thumb(artist.thumbnail ?? artist.avatar, 600)}
							alt=""
							class="absolute inset-0 h-full w-full object-cover"
						/>
					{/if}
					<div class="absolute inset-0 bg-gradient-to-b from-black/50 to-transparent"></div>
					<span class="absolute top-2 left-3 text-sm font-semibold text-white">About the artist</span>
				</button>
				<div class="flex flex-col gap-2 p-3">
					<div class="font-semibold">{artist.name ?? now.artists}</div>
					{#if audience}<div class="text-xs text-muted-foreground">{audience}</div>{/if}
					{#if artist.description}
						<button
							class="text-left text-xs text-muted-foreground {bioOpen ? '' : 'line-clamp-3'}"
							onclick={() => (bioOpen = !bioOpen)}
						>
							{artist.description}
						</button>
					{/if}
					<button
						class="self-start rounded-full border px-4 py-1 text-xs font-semibold hover:border-foreground {artist.subscribed
							? 'border-primary text-primary'
							: ''}"
						onclick={toggleSubscribe}
					>
						{artist.subscribed ? 'Subscribed' : 'Subscribe'}
					</button>
				</div>
			</div>
		{/if}

		{#if next}
			<div class="rounded-xl border bg-card p-3">
				<div class="mb-2 text-sm font-semibold">Next in queue</div>
				<button
					class="flex w-full items-center gap-3 rounded-lg p-1 text-left hover:bg-accent/10"
					onclick={() => api.playIndex(q.currentIndex + 1)}
				>
					{#if next.thumbnail}
						<img src={thumb(next.thumbnail, 96)} alt="" class="h-10 w-10 shrink-0 rounded object-cover" />
					{:else}
						<div class="h-10 w-10 shrink-0 rounded bg-primary/10"></div>
					{/if}
					<div class="min-w-0">
						<div class="truncate text-sm">{next.title}</div>
						<div class="truncate text-xs text-muted-foreground">{next.artists}</div>
					</div>
				</button>
			</div>
		{/if}
	{/if}
</aside>
