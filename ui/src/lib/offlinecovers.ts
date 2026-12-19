import { offlineCovers } from './api';
import { setOfflineCovers } from './thumb';

/** Read downloaded albums' saved covers (download.rs) into `thumb`. At startup, and again after a
 *  download finishes or is removed. */
export async function loadOfflineCovers() {
	try {
		setOfflineCovers(await offlineCovers());
	} catch (e) {
		console.error('offline covers', e);
	}
}
