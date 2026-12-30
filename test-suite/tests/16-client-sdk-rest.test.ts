import { deleteApp, initializeApp } from 'firebase/app';
import {
    arrayRemove,
    arrayUnion,
    connectFirestoreEmulator,
    deleteField,
    doc,
    getDoc,
    getFirestore,
    increment,
    runTransaction,
    serverTimestamp,
    setDoc,
    setLogLevel,
    terminate,
    Timestamp,
    updateDoc,
    writeBatch,
} from 'firebase/firestore/lite';
import { connection, databasePath, editions, readDataRef, writeData } from './utils';

// `firebase/firestore/lite` sends every request over REST (`:batchGet`, `:commit`), as browsers do for transactions.
// The client SDK is subject to the security rules of the Cloud project, so these tests only run against emulators.
const describeEmulator = connection === 'CLOUD FIRESTORE' ? describe.skip : describe;

describeEmulator.each(editions)('$description', fs => {
    // The client SDK logs every rejected request as a warning.
    setLogLevel('error');
    const projectId = databasePath(fs.firestore).split('/')[1];
    const app = initializeApp({ projectId, apiKey: 'fake', appId: '1:1:web:1' }, `rest-${fs.firestore.databaseId}`);
    const db = getFirestore(app, fs.firestore.databaseId);

    beforeAll(() => {
        const { hostname, port } = new URL(`http://${process.env.FIRESTORE_EMULATOR_HOST}`);
        connectFirestoreEmulator(db, hostname, Number(port));
    });

    afterAll(async () => {
        await terminate(db);
        await deleteApp(app);
    });

    /** The same new document for the client SDK (`ref`) and the server SDK (`server`). */
    function newDoc() {
        const server = fs.collection.doc();
        return { server, ref: doc(db, server.path) };
    }

    test('writes and reads documents, including transforms', async () => {
        const { ref } = newDoc();
        const values = { n: 1, float: 1.5, nan: NaN, list: ['a'], nested: { at: new Timestamp(5, 123_000), nothing: null } };
        await setDoc(ref, { ...data(), ...values });
        expect((await getDoc(ref)).data()).toEqual({ ttl: expect.any(Timestamp), ...values });

        await updateDoc(ref, { n: increment(2), list: arrayUnion('b', 'c'), at: serverTimestamp(), float: deleteField(), nan: 0 });
        await updateDoc(ref, { list: arrayRemove('a') });
        expect((await getDoc(ref)).data()).toEqual({
            ttl: expect.any(Timestamp),
            at: expect.any(Timestamp),
            n: 3,
            nan: 0,
            list: ['b', 'c'],
            nested: values.nested,
        });
    });

    test('reports missing documents and failing batches', async () => {
        const [present, missing] = [newDoc(), newDoc()];
        await setDoc(present.ref, { ...data(), n: 1 });
        expect((await getDoc(missing.ref)).exists()).toBeFalse();

        const batch = writeBatch(db).delete(present.ref).update(missing.ref, { n: 1 });
        await expect(batch.commit()).rejects.toMatchObject({ code: 'not-found' });
        expect(await readDataRef(present.server)).toEqual({ n: 1 });
    });

    test('runTransaction retries when a document it only read has changed', async () => {
        const [read, missing, written] = [newDoc(), newDoc(), newDoc()];
        await setDoc(read.ref, { ...data(), n: 1 });
        let attempts = 0;
        await runTransaction(db, async txn => {
            attempts++;
            expect((await txn.get(missing.ref)).exists()).toBeFalse();
            const n: unknown = (await txn.get(read.ref)).data()?.['n'];
            if (attempts === 1) await read.server.update({ n: 2 });
            txn.set(written.ref, { ...data(), n });
        });
        expect(attempts).toBe(2);
        expect(await readDataRef(written.server)).toEqual({ n: 2 });
    });
});

/** `writeData()` for the client SDK, which has its own `Timestamp` class. */
function data() {
    return { ttl: (writeData()['ttl'] as { toDate(): Date }).toDate() };
}
