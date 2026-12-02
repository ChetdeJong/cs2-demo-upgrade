import { usePostHog } from '@posthog/react';
import { useEffect, useReducer, useRef, useState } from 'react';

import type { UpgradeProgress, UpgradeResult } from '@/pkg/cs2_demo_upgrade_wasm';
import type { DemoInfo, Message } from '@/src/worker';

export type Result = Omit<UpgradeResult, 'data'> & { time: number; blob: Blob };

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
			const { data, ...report } = a.result;
			return {
				...state,
				view: 'done',
				busy: false,
				result: { ...report, time: a.time, blob: new Blob([data as Uint8Array<ArrayBuffer>]) },
			};
		}
		case 'error':
			return { ...state, busy: false, error: a.message };
	}
}

export function useUpgrader() {
	const [state, dispatch] = useReducer(reduce, initial);
	const worker = useRef<Worker>(null);
	const fileRef = useRef<File>(null);
	const posthog = usePostHog();

	function spawn() {
		worker.current?.terminate();
		const w = new Worker(new URL('./worker.ts', import.meta.url).href, { type: 'module' });
		const stop = () => {
			w.terminate();
			if (worker.current === w) worker.current = null;
		};
		w.onmessage = ({ data }: MessageEvent<Message>) => {
			if (data.kind === 'done') {
				posthog.capture('demo_upgrade_completed', {
					bytes_in: data.result.bytesIn,
					bytes_out: data.result.bytesOut,
					duration_seconds: data.time,
					patch_from: data.result.patchFromFormatted,
					patch_to: data.result.patchToFormatted,
				});
				posthog.logger.info('demo upgrade completed', {
					bytes_in: data.result.bytesIn,
					bytes_out: data.result.bytesOut,
					duration_seconds: data.time,
					patch_from: data.result.patchFromFormatted,
					patch_to: data.result.patchToFormatted,
				});
			} else if (data.kind === 'error') {
				posthog.logger.error('demo processing failed', { message: data.message });
			}
			if (data.kind !== 'progress') stop();
			dispatch(data);
		};
		w.onerror = (e: ErrorEvent) => {
			stop();
			posthog.logger.error('demo worker failed unexpectedly', { message: e.message || 'unknown' });
			dispatch({ kind: 'error', message: e.message || 'Worker failed unexpectedly' });
		};
		worker.current = w;
		return w;
	}

	useEffect(() => {
		return () => {
			worker.current?.terminate();
			worker.current = null;
		};
	}, []);

	const loading = state.view === 'info' && !state.info && state.error == null;

	function pick(file: File) {
		const w = spawn();
		dispatch({ kind: 'pick', file });
		fileRef.current = file;
		w.postMessage({ kind: 'inspect', file });
	}

	function convert() {
		if (!fileRef.current) return;
		const w = spawn();
		dispatch({ kind: 'convert' });
		posthog.capture('demo_upgrade_started');
		posthog.logger.info('demo upgrade started');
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

export function useObjectUrl(blob: Blob) {
	const [url, setUrl] = useState<string | undefined>(undefined);
	useEffect(() => {
		const objectUrl = URL.createObjectURL(blob);
		setUrl(objectUrl);
		return () => URL.revokeObjectURL(objectUrl);
	}, [blob]);
	return url;
}
