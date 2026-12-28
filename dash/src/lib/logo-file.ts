/** The longest `data:` URL the server takes for one image. */
const LIMIT = 48 * 1024;
/** The longest side of one a client unfolds. */
const LARGEST = 2048;
/** Clients draw a logo at 24 points at most, on screens of up to 3 pixels a point. A PNG this small is under LIMIT whatever it shows. */
const SIDE = 88;

/** An image file as the server takes it: itself when it fits, else drawn small as a PNG. Throws when it is no image. */
export async function logoFromFile(file: File): Promise<string> {
	const url = await new Promise<string>((resolve, reject) => {
		const reader = new FileReader();
		reader.onload = () => resolve(reader.result as string);
		reader.onerror = () => reject(reader.error);
		reader.readAsDataURL(file);
	});
	const picture = new Image();
	picture.src = url;
	await picture.decode();
	// An SVG without a size of its own has none here either: it fills the square.
	const width = picture.naturalWidth || SIDE, height = picture.naturalHeight || SIDE;
	const [, kind, data] = /^data:image\/(svg\+xml|png|webp);base64,(.*)$/.exec(url) ?? [];
	const fits = kind === 'svg+xml' ? atob(data).slice(0, 4096).includes('<svg') : kind && Math.max(width, height) <= LARGEST;
	if (fits && url.length <= LIMIT) return url;
	const scale = SIDE / Math.max(width, height);
	const canvas = document.createElement('canvas');
	canvas.width = Math.max(1, Math.round(width * scale));
	canvas.height = Math.max(1, Math.round(height * scale));
	const context = canvas.getContext('2d')!;
	context.imageSmoothingQuality = 'high';
	context.drawImage(picture, 0, 0, canvas.width, canvas.height);
	return canvas.toDataURL('image/png');
}
