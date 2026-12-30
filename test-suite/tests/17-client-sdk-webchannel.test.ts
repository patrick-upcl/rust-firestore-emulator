import { deleteApp, initializeApp } from 'firebase/app';
import {
    connectFirestoreEmulator,
    deleteDoc,
    doc,
    getDocFromServer,
    increment,
    initializeFirestore,
    onSnapshot,
    query,
    collection,
    serverTimestamp,
    setDoc,
    setLogLevel,
    terminate,
    Timestamp,
    updateDoc,
    where,
    writeBatch,
} from 'firebase/firestore';
import { once } from 'node:events';
import { AddressInfo, connect, createServer, Socket } from 'node:net';
import { connection, databasePath, editions, readDataRef, writeData } from './utils';

// Jest always resolves packages for Node.js, where the client SDK uses gRPC. This loads the build for browsers.
jest.mock('@firebase/firestore', (): unknown =>
    jest.requireActual(require.resolve('@firebase/firestore').replace('index.node.cjs.js', 'index.cjs.js')),
);

// In browsers, the client SDK runs its `Listen` and `Write` streams over WebChannel. It uses `fetch`, so that also works in
// Node.js. Transactions and aggregations need `XMLHttpRequest`; they are plain REST calls, see `16-client-sdk-rest.test.ts`.
// The client SDK is subject to the security rules of the Cloud project, so these tests only run against the emulator.
const transports = [
    { transport: 'streaming', settings: { experimentalAutoDetectLongPolling: false } },
    { transport: 'long polling', settings: { experimentalForceLongPolling: true } },
];
const cases = editions.flatMap(fs => transports.map(transport => ({ ...transport, fs, edition: fs.description })));

(connection === 'RUST EMULATOR' ? describe : describe.skip).each(cases)('$edition, $transport', ({ fs, settings, transport }) => {
    // The client SDK logs every lost connection as a warning.
    setLogLevel('error');
    const projectId = databasePath(fs.firestore).split('/')[1];
    const app = initializeApp({ projectId, apiKey: 'fake' }, `webchannel-${transport}-${fs.firestore.databaseId}`);
    const db = initializeFirestore(app, settings, fs.firestore.databaseId);

    // Forwards everything to the emulator, so that the tests can cut the connections of the client.
    const sockets = new Set<Socket>();
    let requests = '';
    const proxy = createServer(client => {
        const { hostname, port } = new URL(`http://${process.env.FIRESTORE_EMULATOR_HOST}`);
        const server = connect(Number(port), hostname);
        client.on('data', chunk => (requests += chunk.toString()));
        for (const [socket, other] of [
            [client, server],
            [server, client],
        ]) {
            sockets.add(socket);
            socket.on('error', () => {});
            socket.on('close', () => {
                sockets.delete(socket);
                other.destroy();
            });
            socket.pipe(other);
        }
    });

    beforeAll(async () => {
        await once(proxy.listen(0, '127.0.0.1'), 'listening');
        connectFirestoreEmulator(db, '127.0.0.1', (proxy.address() as AddressInfo).port);
    });

    afterAll(async () => {
        await terminate(db);
        await deleteApp(app);
        sockets.forEach(socket => socket.destroy());
        proxy.close();
    });

    test('uses WebChannel', async () => {
        const { ref } = newDoc();
        await setDoc(ref, data());
        await getDocFromServer(ref);
        expect(requests).toInclude('POST /google.firestore.v1.Firestore/Write/channel?');
        expect(requests).toMatch(transport === 'streaming' ? /GET .*Listen.*&CI=0/ : /GET .*Listen.*&CI=1/);
    });

    /** The same new document for the client SDK (`ref`) and the server SDK (`server`). */
    function newDoc() {
        const server = fs.collection.doc();
        return { server, ref: doc(db, server.path) };
    }

    test('writes, and reads them back', async () => {
        const { ref, server } = newDoc();
        const values = { s: 'é 😀 \u2028', nan: NaN, list: [1, null, { a: true }], at: new Timestamp(5, 123_000) };
        await setDoc(ref, { ...data(), ...values, n: 1 });
        await updateDoc(ref, { n: increment(2), now: serverTimestamp() });
        expect((await getDocFromServer(ref)).data()).toEqual({
            ttl: expect.any(Timestamp),
            now: expect.any(Timestamp),
            n: 3,
            ...values,
        });

        const other = newDoc();
        await writeBatch(db)
            .set(other.ref, { ...data(), n: 1 })
            .delete(ref)
            .commit();
        expect((await server.get()).exists).toBeFalse();
        expect(await readDataRef(other.server)).toEqual({ n: 1 });
        await deleteDoc(other.ref);
        expect((await getDocFromServer(other.ref)).exists()).toBeFalse();
    });

    test('goes on after a rejected write', async () => {
        const { ref, server } = newDoc();
        await expect(updateDoc(ref, { n: 1 })).rejects.toMatchObject({ code: 'not-found' });
        await setDoc(ref, { ...data(), n: 2 });
        expect(await readDataRef(server)).toEqual({ n: 2 });
    });

    test('several listeners, also after the connections are cut', async () => {
        const { ref, server } = newDoc();
        const items = collection(ref, 'items');
        const all = listen(onNext => onSnapshot(items, snap => onNext(snap.docs.map(d => d.id))));
        const big = listen(onNext => onSnapshot(query(items, where('n', '>', 1)), snap => onNext(snap.docs.map(d => d.id))));
        const single = listen(onNext => onSnapshot(ref, snap => onNext(snap.exists())));

        await Promise.all([all.until([]), big.until([]), single.until(false)]);
        await server
            .collection('items')
            .doc('a')
            .set(writeData({ n: 1 }));
        await server
            .collection('items')
            .doc('b')
            .set(writeData({ n: 2 }));
        await Promise.all([all.until(['a', 'b']), big.until(['b'])]);

        sockets.forEach(socket => socket.destroy());
        await setDoc(ref, { ...data(), n: 1 });
        await server
            .collection('items')
            .doc('c')
            .set(writeData({ n: 3 }));
        await Promise.all([all.until(['a', 'b', 'c']), big.until(['b', 'c']), single.until(true)]);
        [all, big, single].forEach(listener => listener.stop());
    });
});

function listen<T>(start: (onNext: (value: T) => void) => () => void) {
    let latest: T | undefined;
    let check = () => {};
    const stop = start(value => {
        latest = value;
        check();
    });
    return {
        stop,
        /** Resolves when the latest snapshot is `expected`. */
        until: (expected: T) =>
            new Promise<void>(resolve => {
                check = () => {
                    if (JSON.stringify(latest) === JSON.stringify(expected)) resolve();
                };
                check();
            }),
    };
}

/** `writeData()` for the client SDK, which has its own `Timestamp` class. */
function data() {
    return { ttl: (writeData()['ttl'] as { toDate(): Date }).toDate() };
}
