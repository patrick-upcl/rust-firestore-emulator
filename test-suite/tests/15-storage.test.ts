import { RulesTestEnvironment, assertFails, assertSucceeds, initializeTestEnvironment } from '@firebase/rules-unit-testing';
import { Firestore } from '@google-cloud/firestore';
import { Storage } from '@google-cloud/storage';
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

/** The library behind `firebase-admin/storage`. Only runs when the emulator serves Storage. */
(host ? describe : describe.skip)('Cloud Storage with the server SDK', () => {
    const storage = new Storage({ projectId: 'demo-storage', apiEndpoint: `http://${host}` });
    const bucket = storage.bucket('demo-storage-server.test');

    beforeEach(() => bucket.deleteFiles());

    test.each([true, false])('save, read and delete (resumable: %s)', async resumable => {
        const file = bucket.file('dir/ä + ü?.txt');
        expect(await file.exists()).toEqual([false]);
        await file.save('hello', { resumable, contentType: 'text/plain', metadata: { metadata: { color: 'red' } } });
        expect(await file.exists()).toEqual([true]);
        expect((await file.download()).toString()).toBe('hello');

        await file.setMetadata({ cacheControl: 'no-store', metadata: { color: null, size: 'L' } });
        const [metadata] = await file.getMetadata();
        expect(metadata).toMatchObject({ size: '5', contentType: 'text/plain', cacheControl: 'no-store' });
        expect(metadata.metadata).toEqual({ size: 'L' });

        await file.delete();
        await expect(file.delete()).rejects.toMatchObject({ code: 404 });
    });

    test('upload in chunks', async () => {
        const data = Buffer.alloc(600_000, 'abc');
        await bucket.file('chunks').save(data, { chunkSize: 256 * 1024 });
        expect((await bucket.file('chunks').download())[0].equals(data)).toBe(true);
    });

    test('list pages and delete by prefix', async () => {
        await Promise.all(['a/1', 'a/2', 'a/3', 'b/1'].map(name => bucket.file(name).save(name)));
        const [page, next] = await bucket.getFiles({ prefix: 'a/', maxResults: 2, autoPaginate: false });
        expect(page.map(file => file.name)).toEqual(['a/1', 'a/2']);
        expect(page[0].metadata.size).toBe('3');
        const [rest] = await bucket.getFiles(next);
        expect(rest.map(file => file.name)).toEqual(['a/3']);

        await bucket.deleteFiles({ prefix: 'a/' });
        const [left] = await bucket.getFiles();
        expect(left.map(file => file.name)).toEqual(['b/1']);
    });

    test('what is missing says so', async () => {
        await bucket.file('a').save('a');
        await expect(bucket.file('a').copy('b')).rejects.toMatchObject({ code: 501 });
    });
});

(host ? describe : describe.skip)('Cloud Storage security rules', () => {
    const projectId = 'demo-storage-rules';
    const rules = `
        rules_version = '2';
        service firebase.storage {
          match /b/{bucket}/o {
            match /users/{uid}/{file} {
              allow read: if request.auth.uid == uid;
              allow create: if request.auth.uid == uid && request.resource.size < 1000 * 1000;
              allow update: if request.resource.metadata.color == 'red';
            }
            match /clubs/{club}/{file} {
              allow get: if club in
                firestore.get(/databases/(default)/documents/users/$(request.auth.uid)).data.clubs;
            }
            match /public/{file=**} {
              allow read;
            }
          }
        }`;
    let testEnv: RulesTestEnvironment;

    beforeAll(async () => {
        testEnv = await initializeTestEnvironment({ projectId, storage: { rules } });
    });
    beforeEach(async () => {
        await fetch(`http://${host}/internal/reset`, { method: 'POST' });
        await testEnv.withSecurityRulesDisabled(async context => {
            const names = ['users/alice/x', 'users/bob/x', 'clubs/chess/x', 'public/x'];
            await Promise.all(names.map(name => uploadString(ref(context.storage(), name), 'data')));
        });
    });
    afterAll(() => testEnv.cleanup());

    const alice = () => testEnv.authenticatedContext('alice').storage();
    const anyone = () => testEnv.unauthenticatedContext().storage();

    test('read', async () => {
        await assertSucceeds(getMetadata(ref(alice(), 'users/alice/x')));
        await assertSucceeds(getBytes(ref(alice(), 'users/alice/x')));
        await assertFails(getMetadata(ref(alice(), 'users/bob/x')));
        await assertFails(getBytes(ref(anyone(), 'users/alice/x')));
        await assertSucceeds(getBytes(ref(anyone(), 'public/x')));
        await expect(getBytes(ref(anyone(), 'users/alice/x'))).rejects.toMatchObject({ code: 'storage/unauthorized' });
    });

    test('list', async () => {
        await assertSucceeds(listAll(ref(anyone(), 'public')));
        await assertFails(listAll(ref(anyone(), 'users/alice')));
        await assertFails(listAll(ref(anyone())));
    });

    test('write', async () => {
        await assertSucceeds(uploadString(ref(alice(), 'users/alice/new'), 'data'));
        await assertFails(uploadString(ref(alice(), 'users/bob/new'), 'data'));
        await assertFails(uploadString(ref(alice(), 'users/alice/x'), 'data'));
        await assertSucceeds(updateMetadata(ref(alice(), 'users/alice/x'), { customMetadata: { color: 'red' } }));
        await assertFails(updateMetadata(ref(alice(), 'users/alice/x'), { customMetadata: { color: 'blue' } }));
        await assertFails(deleteObject(ref(alice(), 'users/alice/x')));
    });

    test('resumable upload', async () => {
        const file = ref(alice(), 'users/alice/big');
        await assertFails(uploadBytesResumable(file, new Uint8Array(1000 * 1000)).then());
        await expect(getMetadata(file)).rejects.toMatchObject({ code: 'storage/object-not-found' });
        await assertSucceeds(uploadBytesResumable(file, new Uint8Array(1000 * 1000 - 1)).then());
    });

    test('a download URL does not need permission', async () => {
        const url = await getDownloadURL(ref(alice(), 'users/alice/x'));
        expect((await fetch(url)).status).toBe(200);
        expect((await fetch(url.replace(/token=.*/, 'token=wrong'))).status).toBe(403);
    });

    test('firestore.get()', async () => {
        const firestore = new Firestore({ projectId });
        const user = firestore.doc('users/alice');
        try {
            await user.set({ clubs: ['chess'] });
            await assertSucceeds(getBytes(ref(alice(), 'clubs/chess/x')));
            await user.set({ clubs: ['golf'] });
            await assertFails(getBytes(ref(alice(), 'clubs/chess/x')));
            await user.delete();
            await assertFails(getBytes(ref(alice(), 'clubs/chess/x')));
        } finally {
            await firestore.terminate();
        }
    });

    test('rules that do not compile', async () => {
        const environment = initializeTestEnvironment({ projectId, storage: { rules: 'service firebase.storage {' } });
        await expect(environment).rejects.toThrow(/Error compiling rules/);
        await assertSucceeds(getBytes(ref(anyone(), 'public/x')));
    });
});
