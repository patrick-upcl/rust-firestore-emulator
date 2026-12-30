import { deleteApp, initializeApp } from 'firebase/app';
import {
    DocumentReference,
    Query,
    collection,
    connectFirestoreEmulator,
    disableNetwork,
    doc,
    enableNetwork,
    getDoc,
    getDocs,
    getFirestore,
    limit,
    onSnapshot,
    orderBy,
    query,
    where,
} from 'firebase/firestore';
import { range } from 'lodash';
import { connection, editions, writeData } from './utils';

// The web client SDK has no credentials here, so Cloud Firestore would refuse it unless open Security Rules are deployed. It
// shares one `Listen` stream between all its listeners.
(connection === 'RUST EMULATOR' ? describe : describe.skip).each(editions)('web client SDK, $description', fs => {
    const app = initializeApp({ projectId: 'firestore-test-406503', apiKey: 'unused' }, `web-${fs.firestore.databaseId}`);
    const web = getFirestore(app, fs.firestore.databaseId);
    if (process.env.FIRESTORE_EMULATOR_HOST) {
        const [host, port] = process.env.FIRESTORE_EMULATOR_HOST.split(':');
        connectFirestoreEmulator(web, host, Number(port));
    }
    afterAll(() => deleteApp(app));

    /** A new collection, for the server SDK (that writes) and the web client (that listens). */
    function newCollection() {
        const server = fs.collection.doc().collection('collection');
        return {
            col: collection(web, server.path),
            write: async (docs: Record<string, number | null>) => {
                const batch = fs.firestore.batch();
                for (const [id, n] of Object.entries(docs)) {
                    if (n === null) batch.delete(server.doc(id));
                    else batch.set(server.doc(id), writeData({ n }));
                }
                await batch.commit();
            },
        };
    }

    test.concurrent('getDoc and getDocs, many at once', async () => {
        const { col, write } = newCollection();
        await write({ a: 1, b: 2 });

        await Promise.all(
            range(10).map(async i => {
                expect((await getDoc(doc(col, 'a'))).get('n')).toBe(1);
                expect((await getDoc(doc(col, `missing-${i}`))).exists()).toBeFalse();
                expect((await getDocs(query(col, where('n', '>', i % 3)))).size).toBe(2 - (i % 3));
            }),
        );
    });

    test.concurrent('several listeners each see every commit as one snapshot', async () => {
        const { col, write } = newCollection();
        await write({ a: 1, b: 2 });
        const all = listen(col);
        const ones = listen(query(col, where('n', '==', 1)));
        const top = listen(query(col, orderBy('n'), limit(1)));
        const single = listen(doc(col, 'a'));
        await Promise.all([all.until({ a: 1, b: 2 }), ones.until({ a: 1 }), top.until({ a: 1 }), single.until({ a: 1 })]);

        await write({ a: 3, b: 1, c: 1 });
        await Promise.all([all.until({ a: 3, b: 1, c: 1 }), ones.until({ b: 1, c: 1 }), top.until({ b: 1 }), single.until({ a: 3 })]);

        top.stop();
        await write({ a: null, b: 5 });
        await Promise.all([all.until({ b: 5, c: 1 }), ones.until({ c: 1 }), single.until({})]);

        expect(all.seen).toEqual([
            { a: 1, b: 2 },
            { a: 3, b: 1, c: 1 },
            { b: 5, c: 1 },
        ]);
        expect(ones.seen).toEqual([{ a: 1 }, { b: 1, c: 1 }, { c: 1 }]);
        expect(top.seen).toEqual([{ a: 1 }, { b: 1 }]);
        expect(single.seen).toEqual([{ a: 1 }, { a: 3 }, {}]);
        for (const { stop } of [all, ones, single]) stop();
    });

    test.concurrent('a document that leaves a query is never shown next to newer ones', async () => {
        const { col, write } = newCollection();
        await write({ leaves: 1, stays: 1 });
        const { seen, until, stop } = listen(query(col, where('n', '<', 3)));
        await until({ leaves: 1, stays: 1 });

        await write({ leaves: 9, stays: 2 });
        await until({ stays: 2 });
        await write({ stays: null, enters: 0 });
        await until({ enters: 0 });

        expect(seen).toEqual([{ leaves: 1, stays: 1 }, { stays: 2 }, { enters: 0 }]);
        stop();
    });

    // Enterprise edition has no limit for `in`, so there is nothing to refuse.
    fs.enterprise ||
        test.concurrent('an invalid query fails alone', async () => {
            const { col, write } = newCollection();
            const good = listen(col);
            await good.until({});
            const code = await new Promise(resolve => {
                onSnapshot(
                    query(col, where('n', 'in', range(31))),
                    () => {},
                    err => resolve(err.code),
                );
            });
            expect(code).toBe('invalid-argument');
            await write({ a: 1 });
            await good.until({ a: 1 });
            good.stop();
        });
});

// `disableNetwork` affects the entire client, so this uses its own.
(connection === 'RUST EMULATOR' ? describe : describe.skip).each(editions)('web client SDK offline, $description', fs => {
    test('listeners resume after a lost connection', async () => {
        const app = initializeApp({ projectId: 'firestore-test-406503', apiKey: 'unused' }, `offline-${fs.firestore.databaseId}`);
        const web = getFirestore(app, fs.firestore.databaseId);
        const [host, port] = process.env.FIRESTORE_EMULATOR_HOST!.split(':');
        connectFirestoreEmulator(web, host, Number(port));
        const server = fs.collection.doc().collection('collection');
        const col = collection(web, server.path);
        await Promise.all([server.doc('a').set(writeData({ n: 1 })), server.doc('b').set(writeData({ n: 1 }))]);

        const all = listen(col);
        const ones = listen(query(col, where('n', '==', 1)));
        const deleted = listen(doc(col, 'a'));
        await Promise.all([all.until({ a: 1, b: 1 }), ones.until({ a: 1, b: 1 }), deleted.until({ a: 1 })]);

        await disableNetwork(web);
        await Promise.all([server.doc('a').delete(), server.doc('b').set(writeData({ n: 2 })), server.doc('c').set(writeData({ n: 1 }))]);
        await enableNetwork(web);
        await Promise.all([all.until({ b: 2, c: 1 }), ones.until({ c: 1 }), deleted.until({})]);
        await deleteApp(app);
    });
});

type Numbers = Record<string, number>;

function listen(target: Query | DocumentReference) {
    const seen: Numbers[] = [];
    let check = () => {};
    let fail: (err: Error) => void = () => {};
    const onNext = (docs: Array<{ id: string; get(field: string): unknown }>) => {
        seen.push(Object.fromEntries(docs.map(d => [d.id, d.get('n') as number])));
        check();
    };
    const onError = (err: Error) => fail(err);
    const stop =
        target.type === 'document'
            ? onSnapshot(target, snap => onNext(snap.exists() ? [snap] : []), onError)
            : onSnapshot(target, snap => onNext(snap.docs), onError);
    return {
        seen,
        stop,
        /** Resolves when the latest snapshot has exactly these documents. */
        until: (expected: Numbers) =>
            new Promise<void>((resolve, reject) => {
                const timer = setTimeout(
                    () => reject(new Error(`expected ${JSON.stringify(expected)}, got ${JSON.stringify(seen)}`)),
                    5_000,
                );
                fail = reject;
                check = () => {
                    const last = seen.at(-1);
                    if (!last || Object.keys(last).length !== Object.keys(expected).length) return;
                    if (!Object.entries(expected).every(([id, n]) => last[id] === n)) return;
                    clearTimeout(timer);
                    resolve();
                };
                check();
            }),
    };
}
