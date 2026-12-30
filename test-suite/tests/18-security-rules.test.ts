import { RulesTestEnvironment, assertFails, assertSucceeds, initializeTestEnvironment } from '@firebase/rules-unit-testing';
import { Firestore as ServerFirestore } from '@google-cloud/firestore';
import { deleteApp, initializeApp } from 'firebase/app';
import {
    DocumentSnapshot,
    QuerySnapshot,
    collection,
    collectionGroup,
    deleteDoc,
    doc,
    getCountFromServer,
    getDoc,
    getDocs,
    increment,
    limit,
    onSnapshot,
    or,
    query,
    runTransaction,
    serverTimestamp,
    setDoc,
    setLogLevel,
    updateDoc,
    where,
    writeBatch,
} from 'firebase/firestore';
import * as lite from 'firebase/firestore/lite';
import { connection } from './utils';

// Loads its own rules, for a project that no other test uses, so it cannot run on Cloud Firestore.
(connection === 'RUST EMULATOR' ? describe : describe.skip)('Security Rules', () => {
    const projectId = 'demo-security-rules';
    const rules = `
        rules_version = '2';
        service cloud.firestore {
          match /databases/{database}/documents {
            function team(id) {
              return get(/databases/$(database)/documents/teams/$(id)).data;
            }
            match /notes/{note} {
              allow read: if resource.data.owner == request.auth.uid;
              allow create: if request.resource.data.owner == request.auth.uid
                && request.resource.data.createdAt == request.time;
              allow update: if resource.data.owner == request.auth.uid
                && request.resource.data.diff(resource.data).affectedKeys().hasOnly(['n']);
            }
            match /orders/{order} {
              allow create: if getAfter(/databases/$(database)/documents/stock/$(request.resource.data.item)).data.left
                == get(/databases/$(database)/documents/stock/$(request.resource.data.item)).data.left - 1;
            }
            match /stock/{item} {
              allow get, update: if request.auth != null;
            }
            match /shared/{note} {
              allow get: if request.auth.uid in team(resource.data.team).members;
            }
            match /pages/{page} {
              allow list: if request.query.limit <= 10;
            }
            match /{path=**}/comments/{comment} {
              allow read: if resource.data.public == true;
            }
            match /admin/{document=**} {
              allow read: if request.auth.token.role == 'admin';
            }
          }
        }`;
    let testEnv: RulesTestEnvironment;
    let server: ServerFirestore;

    beforeAll(async () => {
        // Every refused request is logged as a warning.
        setLogLevel('error');
        lite.setLogLevel('error');
        testEnv = await initializeTestEnvironment({ projectId, firestore: { rules } });
        server = new ServerFirestore({ projectId });
    });
    beforeEach(async () => {
        await testEnv.clearFirestore();
        await server
            .batch()
            .set(server.doc('notes/a'), { owner: 'alice', n: 1 })
            .set(server.doc('notes/b'), { owner: 'bob', n: 1 })
            .set(server.doc('teams/red'), { members: ['alice'] })
            .set(server.doc('shared/s'), { team: 'red' })
            .set(server.doc('pages/p'), { n: 1 })
            .set(server.doc('posts/p/comments/c'), { public: true })
            .set(server.doc('admin/settings'), { n: 1 })
            .set(server.doc('stock/pen'), { left: 5 })
            .commit();
    });
    afterAll(async () => {
        await testEnv.cleanup();
        await server.terminate();
    });

    const alice = (claims?: Record<string, unknown>) => testEnv.authenticatedContext('alice', claims).firestore();
    const anyone = () => testEnv.unauthenticatedContext().firestore();

    test('get', async () => {
        await assertSucceeds(getDoc(doc(alice(), 'notes/a')));
        await assertFails(getDoc(doc(alice(), 'notes/b')));
        await assertFails(getDoc(doc(anyone(), 'notes/a')));
        await assertSucceeds(getDoc(doc(alice(), 'shared/s')));
        await assertFails(getDoc(doc(anyone(), 'shared/s')));
        await expect(getDoc(doc(anyone(), 'notes/a'))).rejects.toMatchObject({ code: 'permission-denied' });
    });

    test('custom claims', async () => {
        await assertSucceeds(getDoc(doc(alice({ role: 'admin' }), 'admin/settings')));
        await assertFails(getDoc(doc(alice(), 'admin/settings')));
    });

    test('a query must prove what the rules ask for', async () => {
        const notes = collection(alice(), 'notes');
        const found = await assertSucceeds(getDocs(query(notes, where('owner', '==', 'alice'))));
        expect(found.docs.map(d => d.id)).toEqual(['a']);
        await assertSucceeds(getDocs(query(notes, where('owner', '==', 'alice'), where('n', '>', 0))));
        await assertSucceeds(getDocs(query(notes, where('owner', 'in', ['alice']))));
        await assertFails(getDocs(notes));
        await assertFails(getDocs(query(notes, where('owner', 'in', ['alice', 'bob']))));
        await assertFails(getDocs(query(notes, or(where('owner', '==', 'alice'), where('n', '==', 1)))));

        await assertSucceeds(getDocs(query(collection(anyone(), 'pages'), limit(10))));
        await assertFails(getDocs(query(collection(anyone(), 'pages'), limit(11))));
        await assertFails(getDocs(collection(anyone(), 'pages')));

        const comments = collectionGroup(anyone(), 'comments');
        await assertSucceeds(getDocs(query(comments, where('public', '==', true))));
        await assertFails(getDocs(comments));
    });

    test('count', async () => {
        const notes = collection(alice(), 'notes');
        await assertSucceeds(getCountFromServer(query(notes, where('owner', '==', 'alice'))));
        await assertFails(getCountFromServer(notes));
    });

    test('onSnapshot', async () => {
        const db = alice();
        // Two refused listeners must not disturb the third, which shares their stream.
        const refused = [
            new Promise((_, reject) => onSnapshot(doc(db, 'notes/b'), () => undefined, reject)),
            new Promise((_, reject) => onSnapshot(collection(db, 'notes'), () => undefined, reject)),
        ];
        const seen: number[] = [];
        let failed: unknown;
        const unsubscribe = onSnapshot(
            query(collection(db, 'notes'), where('owner', '==', 'alice')),
            (snapshot: QuerySnapshot) => seen.push(snapshot.docs[0]?.get('n') as number),
            error => (failed = error),
        );
        try {
            for (const promise of refused) await expect(promise).rejects.toMatchObject({ code: 'permission-denied' });
            await server.doc('notes/a').update({ n: 2 });
            await waitFor(() => seen.at(-1) === 2);
            expect(failed).toBeUndefined();
        } finally {
            unsubscribe();
        }
    });

    test('onSnapshot ends when a document is no longer allowed', async () => {
        const seen: DocumentSnapshot[] = [];
        const ended = new Promise((_, reject) => onSnapshot(doc(alice(), 'notes/a'), snapshot => seen.push(snapshot), reject));
        ended.catch(() => undefined);
        await waitFor(() => seen.length > 0);
        await server.doc('notes/a').update({ owner: 'bob', secret: true });
        await expect(ended).rejects.toMatchObject({ code: 'permission-denied' });
        expect(seen.some(snapshot => snapshot.get('secret') === true)).toBe(false);
    });

    test('create, update and delete', async () => {
        const mine = doc(alice(), 'notes/new');
        await assertSucceeds(setDoc(mine, { owner: 'alice', n: 1, createdAt: serverTimestamp() }));
        await assertFails(setDoc(doc(alice(), 'notes/other'), { owner: 'alice', n: 1, createdAt: new Date(0) }));
        await assertFails(setDoc(doc(alice(), 'notes/other'), { owner: 'bob', createdAt: serverTimestamp() }));
        await assertSucceeds(updateDoc(mine, { n: increment(1) }));
        await assertFails(updateDoc(mine, { owner: 'bob' }));
        await assertFails(updateDoc(doc(alice(), 'notes/b'), { n: 2 }));
        await assertFails(deleteDoc(mine));
        expect((await server.doc('notes/new').get()).get('n')).toBe(2);
        expect((await server.doc('notes/other').get()).exists).toBe(false);
    });

    test('a batch with getAfter()', async () => {
        const db = alice();
        const order = doc(db, 'orders/o');
        await assertFails(setDoc(order, { item: 'pen' }));
        const batch = writeBatch(db);
        batch.set(order, { item: 'pen' });
        batch.update(doc(db, 'stock/pen'), { left: increment(-1) });
        await assertSucceeds(batch.commit());
        expect((await server.doc('stock/pen').get()).get('left')).toBe(4);

        const denied = writeBatch(db);
        denied.update(doc(db, 'stock/pen'), { left: 100 });
        denied.set(doc(db, 'nowhere/x'), {});
        await assertFails(denied.commit());
        expect((await server.doc('stock/pen').get()).get('left')).toBe(4);
    });

    test('transactions', async () => {
        const db = alice();
        const pen = doc(db, 'stock/pen');
        // The note is only read, so the SDK confirms it with a `verify` write.
        const left = await assertSucceeds(
            runTransaction(db, async transaction => {
                await transaction.get(doc(db, 'notes/a'));
                const { left } = (await transaction.get(pen)).data() as { left: number };
                transaction.update(pen, { left: left - 1 });
                transaction.set(doc(db, 'orders/t'), { item: 'pen' });
                return left;
            }),
        );
        expect(left).toBe(5);
        await assertFails(runTransaction(db, transaction => transaction.get(doc(db, 'notes/b'))));

        // The SDK runs a transaction again when another client was faster.
        const buy = () =>
            runTransaction(db, async transaction => {
                const { left } = (await transaction.get(pen)).data() as { left: number };
                transaction.update(pen, { left: left - 1 });
            });
        await Promise.all([buy(), buy(), buy()]);
        expect((await server.doc('stock/pen').get()).get('left')).toBe(1);
    });

    test('a refused write is undone in the local view', async () => {
        const seen: unknown[] = [];
        const note = doc(alice(), 'notes/a');
        const unsubscribe = onSnapshot(note, snapshot => seen.push(snapshot.get('owner')));
        try {
            await waitFor(() => seen.length > 0);
            await assertFails(updateDoc(note, { owner: 'bob' }));
            await waitFor(() => seen.length === 3);
            expect(seen).toEqual(['alice', 'bob', 'alice']);
        } finally {
            unsubscribe();
        }
    });

    test('the REST API', async () => {
        const app = initializeApp({ projectId, apiKey: 'fake' }, 'security-rules');
        const db = lite.getFirestore(app);
        const [host, port] = process.env.FIRESTORE_EMULATOR_HOST!.split(':');
        lite.connectFirestoreEmulator(db, host, Number(port), { mockUserToken: { sub: 'alice' } });
        const notes = lite.collection(db, 'notes');
        await assertSucceeds(lite.getDoc(lite.doc(notes, 'a')));
        await assertFails(lite.getDoc(lite.doc(notes, 'b')));
        await assertSucceeds(lite.getDocs(lite.query(notes, lite.where('owner', '==', 'alice'))));
        await assertFails(lite.getDocs(notes));
        await assertSucceeds(lite.updateDoc(lite.doc(notes, 'a'), { n: 2 }));
        await assertFails(lite.updateDoc(lite.doc(notes, 'b'), { n: 2 }));
        await deleteApp(app);
    });

    test('server SDKs have full access', async () => {
        expect((await server.collection('notes').get()).size).toBe(2);
        expect((await server.doc('nowhere/x').get()).exists).toBe(false);
        expect((await server.listCollections()).length).toBeGreaterThan(0);
    });

    test('rules that do not compile keep the previous ones', async () => {
        const broken = initializeTestEnvironment({ projectId, firestore: { rules: 'service cloud.firestore {' } });
        await expect(broken).rejects.toThrow(/Error compiling rules/);
        await assertSucceeds(getDoc(doc(alice(), 'notes/a')));
        await assertFails(getDoc(doc(alice(), 'notes/b')));
    });
});

async function waitFor(condition: () => boolean) {
    const deadline = Date.now() + 5000;
    while (!condition()) {
        if (Date.now() > deadline) throw new Error('timed out');
        await new Promise(resolve => setTimeout(resolve, 10));
    }
}
