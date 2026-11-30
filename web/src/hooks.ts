import { useEffect, useReducer, useRef, useState } from 'react';

import type { UpgradeProgress, UpgradeResult } from '@/pkg/cs2_demo_upgrade_wasm';
import type { DemoInfo, Message } from '@/src/worker';

export type Result = {
	time: number;
} & UpgradeResult;

interface State {
	file: File | null;
	info: DemoInfo | null;
	view: 'empty' | 'info' | 'progress' | 'done';
	busy: boolean;
	progress: UpgradeProgress | null;
	result: Result | null;
	error: string | null;
	run: number;
}

type Action = Message | { kind: 'pick'; file: File } | { kind: 'convert' };

const initial: State = {
	file: null,
	info: null,
	view: 'empty',
	busy: false,
	progress: null,
	result: null,
	error: null,
	run: 0,
};

function reduce(state: State, a: Action): State {
	switch (a.kind) {
		case 'pick':
			return { ...initial, run: state.run, file: a.file, view: 'info' };
		case 'convert':
			return {
				...state,
				view: 'progress',
				busy: true,
				progress: null,
				error: null,
				run: state.run + 1,
			};
		case 'info':
			return { ...state, info: a.data };
		case 'progress':
			return { ...state, progress: { ...a.data } };
		case 'done': {
			return { ...state, view: 'done', busy: false, result: { ...a.result, time: a.time } };
		}
		case 'error':
			return { ...state, busy: false, error: a.message };
	}
}

export function useUpgrader() {
	const [state, dispatch] = useReducer(reduce, initial);
	const worker = useRef<Worker>(null);
	const fileRef = useRef<File>(null);

	function restart() {
		worker.current?.terminate();
		const w = new Worker(new URL('./worker.ts', import.meta.url).href, { type: 'module' });
		w.onmessage = ({ data }: MessageEvent<Message>) => {
			dispatch(data);
		};
		w.onerror = (e: ErrorEvent) => {
			w.terminate();
			worker.current = null;
			dispatch({ kind: 'error', message: e.message || 'Worker failed unexpectedly' });
		};
		worker.current = w;
		return w;
	}

	useEffect(() => {
		restart();
		return () => {
			worker.current?.terminate();
			worker.current = null;
		};
	}, []);

	const loading = state.view === 'info' && !state.info && state.error == null;

	function pick(file: File) {
		const w = !worker.current || state.busy || loading ? restart() : worker.current;
		dispatch({ kind: 'pick', file });
		fileRef.current = file;
		w.postMessage({ kind: 'inspect', file });
	}

	function convert() {
		if (!fileRef.current) return;
		const w = worker.current ?? restart();
		dispatch({ kind: 'convert' });
		w.postMessage({ kind: 'upgrade', file: fileRef.current });
	}

	return { ...state, loading, pick, convert };
}

export function useElapsed(running: boolean) {
	const [elapsed, setElapsed] = useState(0);
	useEffect(() => {
		if (!running) return;
		const started = performance.now();
		const timer = setInterval(() => setElapsed((performance.now() - started) / 1000), 500);
		return () => clearInterval(timer);
	}, [running]);
	return elapsed;
}

export function useObjectUrl(data: Uint8Array) {
	const [url, setUrl] = useState<string | undefined>(undefined);
	useEffect(() => {
		const objectUrl = URL.createObjectURL(new Blob([data as Uint8Array<ArrayBuffer>]));
		setUrl(objectUrl);
		return () => URL.revokeObjectURL(objectUrl);
	}, [data]);
	return url;
}
