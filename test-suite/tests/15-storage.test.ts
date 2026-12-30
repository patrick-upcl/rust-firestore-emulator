import { FirebaseApp, deleteApp, initializeApp } from 'firebase/app';
import {
    FirebaseStorage,
    connectStorageEmulator,
    deleteObject,
    getBytes,
    getDownloadURL,
    getMetadata,
    getStorage,
    list,
    listAll,
    ref,
    updateMetadata,
    uploadBytes,
    uploadBytesResumable,
    uploadString,
} from 'firebase/storage';

const host = process.env['FIREBASE_STORAGE_EMULATOR_HOST'];

/** The web client SDK for Cloud Storage. Only runs when the emulator serves Storage. */
(host ? describe : describe.skip)('Cloud Storage for Firebase', () => {
    let app: FirebaseApp;
    let storage: FirebaseStorage;

    beforeAll(() => {
        app = initializeApp({ projectId: 'demo-storage', storageBucket: 'demo-storage.test' }, 'storage');
        storage = getStorage(app);
        const [hostname, port] = host!.split(':');
        connectStorageEmulator(storage, hostname, Number(port), { mockUserToken: 'owner' });
    });
    beforeEach(async () => {
        const response = await fetch(`http://${host}/internal/reset`, { method: 'POST' });
        expect(response.status).toBe(200);
    });
    afterAll(() => deleteApp(app));

    test('small upload', async () => {
        const file = ref(storage, 'dir/ä + ü?.txt');
        const { metadata } = await uploadString(file, 'hello', 'raw', {
            contentType: 'text/plain',
            customMetadata: { color: 'red' },
        });
        expect(metadata).toMatchObject({
            bucket: 'demo-storage.test',
            fullPath: 'dir/ä + ü?.txt',
            name: 'ä + ü?.txt',
            size: 5,
            contentType: 'text/plain',
            customMetadata: { color: 'red' },
            md5Hash: 'XUFAKrxLKna5cZ2REBfFkg==',
        });
        expect(await getMetadata(file)).toMatchObject({ generation: metadata.generation, size: 5 });
        expect(Buffer.from(await getBytes(file)).toString()).toBe('hello');
        expect((await getBytes(file, 2)).byteLength).toBe(2);
    });

    test('resumable upload in several chunks', async () => {
        const data = new Uint8Array(3 * 1024 * 1024 + 1).map((_, i) => i % 251);
        const file = ref(storage, 'big');
        const task = uploadBytesResumable(file, data, { contentType: 'image/png' });
        const progress: number[] = [];
        task.on('state_changed', ({ bytesTransferred }) => progress.push(bytesTransferred));
        const { metadata } = await task;
        expect(metadata).toMatchObject({ size: data.length, contentType: 'image/png' });
        expect(new Set(progress).size).toBeGreaterThan(2);
        expect(Buffer.from(await getBytes(file)).equals(Buffer.from(data))).toBe(true);
    });

    test('pause and resume', async () => {
        const data = new Uint8Array(2 * 1024 * 1024).fill(7);
        const task = uploadBytesResumable(ref(storage, 'paused'), data);
        await new Promise<void>(resolve => {
            const unsubscribe = task.on('state_changed', ({ state, bytesTransferred }) => {
                if (state === 'paused') {
                    unsubscribe();
                    resolve();
                } else if (bytesTransferred > 0) task.pause();
            });
        });
        await expect(getMetadata(ref(storage, 'paused'))).rejects.toMatchObject({ code: 'storage/object-not-found' });
        task.resume();
        expect((await task).metadata.size).toBe(data.length);
    });

    test('download URL', async () => {
        const file = ref(storage, 'a/b');
        await uploadString(file, 'hello');
        const response = await fetch(await getDownloadURL(file));
        expect(response.status).toBe(200);
        expect(await response.text()).toBe('hello');
    });

    test('update metadata', async () => {
        const file = ref(storage, 'x');
        await uploadBytes(file, new Uint8Array(1), { contentType: 'a/b', customMetadata: { a: '1', b: '2' } });
        await updateMetadata(file, { cacheControl: 'no-store', customMetadata: { b: '3' } });
        const metadata = await updateMetadata(file, { contentType: null as unknown as string });
        expect(metadata).toMatchObject({ cacheControl: 'no-store', customMetadata: { a: '1', b: '3' }, metageneration: '3' });
        expect(metadata.contentType).toBeUndefined();
    });

    test('list', async () => {
        await Promise.all(['a', 'dir/1', 'dir/2', 'dir/sub/3'].map(name => uploadString(ref(storage, name), 'x')));
        const root = await listAll(ref(storage));
        expect(root.items.map(item => item.fullPath)).toEqual(['a']);
        expect(root.prefixes.map(prefix => prefix.fullPath)).toEqual(['dir']);

        const first = await list(ref(storage, 'dir'), { maxResults: 2 });
        expect(first.items.map(item => item.name)).toEqual(['1', '2']);
        const second = await list(ref(storage, 'dir'), { maxResults: 2, pageToken: first.nextPageToken });
        expect(second.prefixes.map(prefix => prefix.fullPath)).toEqual(['dir/sub']);
        expect(second.nextPageToken).toBeUndefined();
    });

    test('delete', async () => {
        const file = ref(storage, 'x');
        await uploadString(file, 'x');
        await deleteObject(file);
        const notFound = { code: 'storage/object-not-found' };
        await expect(deleteObject(file)).rejects.toMatchObject(notFound);
        await expect(getMetadata(file)).rejects.toMatchObject(notFound);
        await expect(getBytes(file)).rejects.toMatchObject(notFound);
    });
});
