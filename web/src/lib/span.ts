/** A span of minutes or days as one number and its largest whole unit: 60 min is "1 hour", 365 days "1 year". */
export function span(value: number, unit: 'minute' | 'day', locale: string): string {
	const steps: [number, 'year' | 'day' | 'hour' | 'minute'][] =
		unit === 'minute' ? [[1440, 'day'], [60, 'hour'], [1, 'minute']] : [[365, 'year'], [1, 'day']];
	const [size, name] = steps.find(([size]) => value % size === 0) ?? steps[steps.length - 1];
	return new Intl.NumberFormat(locale, { style: 'unit', unit: name, unitDisplay: 'long' }).format(value / size);
}
