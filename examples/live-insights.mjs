// Each source sends a replacement snapshot. Aggregate counts before taking
// ratios. Arrival rates and timestamped activity measure different things.
export const FRESH_MS = 90_000;
export const fields = ["inputTokens","outputTokens","cacheCreationTokens","cacheReadTokens"];
const costCounts = ["zeroCostTokens","zeroChargeTokens","unpricedRows"];
const count = n => Number.isSafeInteger(n) && n >= 0;
const amount = n => Number.isFinite(n) && n >= 0;
const total = row => fields.reduce((sum,k)=>sum + row[k],0);
const share = row => {
  const input = row.inputTokens + row.cacheReadTokens + row.cacheCreationTokens;
  return input ? row.cacheReadTokens / input : null;
};

function add(rows,key) {
  const sum = rows.reduce((n,row)=>n + row[key],0);
  if (!amount(sum) || (key.endsWith("Tokens") && !count(sum))) throw Error("Counter exceeds the safe number range.");
  return sum;
}

export function totals(rows) {
  const out = {};
  for (const key of [...fields,"totalTokens"]) out[key] = rows.length ? add(rows,key) : null;
  if (rows.length && rows.every(row=>row.cost != null)) {
    out.cost = add(rows,"cost");
    for (const key of costCounts) {
      const value = rows.reduce((n,r)=>n + (r[key] ?? 0),0);
      if (!count(value)) throw Error("Counter exceeds the safe number range.");
      if (value) out[key] = value;
    }
  }
  return out;
}

// Pick out known public fields, including inside the optional breakdown. No
// unrecognized log fields or provider metadata reach the local web viewer.
export function readTotals(row, noCost = false) {
  if (!row || !fields.every(k=>count(row[k])) || !count(row.totalTokens) || row.totalTokens !== total(row)
    || (!noCost && ((row.cost != null && !amount(row.cost))
      || costCounts.some(k=>row[k] != null && (row.cost == null || !count(row[k])))
      || (row.zeroCostTokens ?? 0) > row.totalTokens
      || (row.cost === 0 && (row.zeroCostTokens ?? 0) !== row.totalTokens)
      || (row.zeroChargeTokens ?? 0) > (row.zeroCostTokens ?? 0)))) throw Error("Invalid totals.");
  const out = {};
  for (const k of [...fields,"totalTokens"]) out[k] = row[k];
  if (!noCost && row.cost != null) {
    out.cost = row.cost;
    for (const key of costCounts) if (row[key]) out[key] = row[key];
  }
  return out;
}

function safeModel(value) {
  return typeof value === "string" && value.length && value.trim() === value && Buffer.byteLength(value) <= 256
    && !/^[.~\/]|[:][\/]|[\\@\p{Cc}\p{Cf}]/u.test(value)
    && value.split("/").every(part=>part && part !== ".." && part !== ".");
}

function fits(part,whole) {
  return fields.every(k=>part[k] <= whole[k])
    && costCounts.every(k=>(part[k] ?? 0) <= (whole[k] ?? 0))
    && uncertainTokens(part) <= uncertainTokens(whole)
    // Zero-cost tokens outside the subset must fit in the remaining usage.
    && (whole.zeroCostTokens ?? 0) - (part.zeroCostTokens ?? 0) <= whole.totalTokens - part.totalTokens
    && (whole.cost == null || part.cost <= whole.cost + 1e-8 * Math.max(1,whole.cost));
}

export function uncertainTokens(row) {
  return (row.zeroCostTokens ?? 0) - (row.zeroChargeTokens ?? 0);
}

function summary(rows) {
  const sum = totals(rows);
  sum.cacheReadShare = share(sum);
  return sum;
}

function modelTotals(rows) {
  const groups = new Map();
  for (const row of rows) {
    if (!safeModel(row.model)) continue;
    const group = groups.get(row.model) ?? [];
    group.push(row);
    groups.set(row.model,group);
  }
  return Array.from(groups,([model,items])=>({model,...summary(items)}))
    .sort((a,b)=>b.totalTokens-a.totalTokens || a.model.localeCompare(b.model));
}

export function readInsights(info, today, at) {
  const invalid = () => { throw Error("Missing or inconsistent insights. Check stream --insights on this host."); };
  if (!Array.isArray(info?.modelsToday) || !Array.isArray(info.tokensByMinute)) invalid();
  const read = row => {
    const totals = readTotals(row,today.cost == null);
    if (today.cost != null && totals.cost == null) invalid();
    return totals;
  };
  const short = read(info.last60s);
  const long = read(info.last300s);
  const buckets = info.tokensByMinute;
  // A five-minute window can cross UTC midnight, so today's numbers are
  // only an upper bound for models, never for the trailing windows.
  if (buckets.length !== 5 || !buckets.every(count) || buckets[4] !== short.totalTokens
    || buckets.reduce((n,v)=>n+v,0) !== long.totalTokens || !fits(short,long)) invalid();
  const last = info.lastActivityInWindowAt == null ? null : Date.parse(info.lastActivityInWindowAt);
  if ((last == null) !== (long.totalTokens === 0)) invalid();
  if (last != null && (!Number.isFinite(last) || last > at || last <= at-300000
    || buckets.findLastIndex(n=>n>0) !== 4-Math.floor((at-last)/60000))) invalid();
  const models = info.modelsToday.map(item=>({...read(item),model:item.model}));
  const named = totals(models);
  if (models.length && !fits(named,today)) invalid();
  if (info.unattributedModelTokensToday !== today.totalTokens - (named.totalTokens ?? 0)) invalid();
  // Some readers hide the charge but still name a model that only incurred a fee.
  const visible = today.cost == null ? models.filter(m=>m.totalTokens > 0) : models;
  return {
    modelsToday:modelTotals(visible),
    lastActivityInWindowAt:last == null ? null : new Date(last).toISOString(),
    tokensByMinute:[...buckets],
    last60s:{...short,cacheReadShare:share(short)},
    last300s:{...long,cacheReadShare:share(long)},
  };
}

function dailyDetails(today,modelsToday) {
  const details = {
    cacheReadShareToday:share(today), modelsToday,
    unattributedModelTokensToday:today.totalTokens - add(modelsToday,"totalTokens"),
  };
  // A filtered model name or a charge without token counts can leave real
  // spend outside the named model rows. Keep it visible, even with 0 tokens.
  if (today.cost != null) {
    const remaining = today.cost - add(modelsToday,"cost");
    if (remaining > 1e-8 * Math.max(1,today.cost)) details.unattributedModelCostToday = remaining;
  }
  return details;
}

function recentDetails(last60s,last300s,tokensByMinute) {
  return {last60s,last300s,tokensByMinute,
    tokensPerSecond60s:last60s.totalTokens/60,outputTokensPerSecond60s:last60s.outputTokens/60};
}

export function sourceInsights(row,details,now) {
  const daily = dailyDetails(row,details.modelsToday);
  if (row.status !== "live") return daily;
  const {last60s,last300s,tokensByMinute,lastActivityInWindowAt} = details;
  const last = Date.parse(lastActivityInWindowAt);
  return {...daily,...recentDetails(last60s,last300s,tokensByMinute),lastActivityInWindowAt,
    activeWithin90s:last <= now && last >= now-FRESH_MS};
}

function combinedInsights(today,known,live) {
  const models = modelTotals(known.flatMap(row=>row.insights.modelsToday));
  const result = {
    ...(known.length ? dailyDetails(today,models) : {}),
    reportingSources:live.length,
    activeSources:live.filter(row=>row.insights.activeWithin90s).length,
  };
  if (!live.length) return result;
  // Each interval ends at that reader's own observation time. Publish the
  // actual range so consumers can judge the skew between the windows.
  const times = live.map(row=>Date.parse(row.observedAt));
  const minute = summary(live.map(row=>row.insights.last60s));
  const five = summary(live.map(row=>row.insights.last300s));
  const buckets = Array.from({length:5},(_,i)=>live.reduce((sum,row)=>sum+row.insights.tokensByMinute[i],0));
  return {...result,...recentDetails(minute,five,buckets),
    oldestObservation:new Date(Math.min(...times)).toISOString(),
    newestObservation:new Date(Math.max(...times)).toISOString()};
}

export function combine(rows,insights) {
  const known = rows.filter(r=>r.totalTokens != null);
  const live = rows.filter(r=>r.status === "live");
  const group = {complete:live.length === rows.length,...totals(known),
    tokensPerMinute:live.length ? add(live,"tokensPerMinute") : null};
  if (insights) group.insights = combinedInsights(group,known,live);
  return group;
}

export function devices(rows,insights) {
  const groups = new Map();
  for (const row of rows) {
    const id = row.id.split(":")[0];
    const key = id.toLowerCase();
    if (!groups.has(key)) groups.set(key,{id,items:[]});
    groups.get(key).items.push(row);
  }
  return Array.from(groups.values(),({id,items})=>{
    const states = new Set(items.map(item=>item.status));
    return {id,sourceCount:items.length,status:states.size===1 ? items[0].status : "partial",
      ...combine(items,insights)};
  });
}
