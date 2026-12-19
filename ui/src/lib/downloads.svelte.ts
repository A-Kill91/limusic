// Which songs are downloaded (download.rs), for the ⋯ menu's Download / Remove download. Playback
// needs none of this: the backend plays a downloaded file by itself wherever the song is played.
import { SvelteSet } from 'svelte/reactivity';
import * as api from './api';
import type { SongItem } from './api';
import { loadOfflineCovers } from './offlinecovers';
import { toast } from './player.svelte';

/** Every videoId with a file on disk, from an album or on its own. */
export const downloaded = new SvelteSet<string>();
/** Songs being fetched on their own right now. */
export const downloadingSongs = new SvelteSet<string>();

async function refresh() {
	try {
		const ids = await api.downloadedIds();
		downloaded.clear();
		for (const id of ids) downloaded.add(id);
	} catch (e) {
		console.error('downloaded ids', e);
	}
}

/** Once, from the root layout. Returns the teardown. */
export function initDownloads(): () => void {
	refresh();
	const song = api.onSongDownload((p) => {
		downloadingSongs.delete(p.videoId);
		if (p.ok) {
			downloaded.add(p.videoId);
			loadOfflineCovers();
			toast.success(`Downloaded “${p.title}”: it plays offline now`);
		} else {
			toast.error(`Couldn't download “${p.title}”${p.error ? `: ${p.error}` : ''}`);
		}
	});
	const album = api.onAlbumDownload((p) => {
		if (p.finished) refresh();
	});
	return () => {
		song.then((f) => f());
		album.then((f) => f());
	};
}

export async function downloadSong(song: SongItem) {
	if (downloadingSongs.has(song.video_id)) return;
	downloadingSongs.add(song.video_id);
	try {
		await api.downloadSong(song);
		toast.success(`Downloading “${song.title}”…`);
	} catch (e) {
		downloadingSongs.delete(song.video_id);
		toast.error(String(e));
	}
}

export async function removeSongDownload(song: SongItem) {
	try {
		await api.removeSongDownload(song.video_id);
		await refresh();
		loadOfflineCovers();
		toast.success(
			downloaded.has(song.video_id)
				? 'Removed. It stays downloaded with its album.'
				: 'Download removed'
		);
	} catch (e) {
		toast.error(String(e));
	}
}
