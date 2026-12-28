import { isSafeCoverImageUrl } from './imageCompress';
import type { IngestRecipeRequest, Recipe } from './types';

export const DEMO_RECIPES: Recipe[] = [
  {
    id: 'demo-teriyaki-chicken',
    owner_id: 'demo-user',
    title: '皮パリ極上照り焼きチキン',
    summary: '皮目からじっくり焼いてパリッとジューシー。甘辛だれがごはんに合う定番おかず。',
    servings: 2,
    cook_time_minutes: 15,
    tags: ['鶏肉', 'メイン', '定番', '時短'],
    ingredients: [
      { name: '鶏もも肉', amount: 300, unit: 'g', note: '厚みを均一に開く', group: 'メイン' },
      { name: '塩', amount: 0.25, unit: '小さじ', note: '下味用', group: 'メイン' },
      { name: '片栗粉', amount: 1, unit: '大さじ', note: '薄くまぶす', group: 'メイン' },
      { name: 'サラダ油', amount: 0.5, unit: '小さじ', note: null, group: 'メイン' },
      { name: '醤油', amount: 2, unit: '大さじ', note: null, group: '甘辛たれ' },
      { name: 'みりん', amount: 2, unit: '大さじ', note: null, group: '甘辛たれ' },
      { name: '料理酒', amount: 1.5, unit: '大さじ', note: null, group: '甘辛たれ' },
      { name: '砂糖', amount: 0.5, unit: '大さじ', note: null, group: '甘辛たれ' },
    ],
    steps: [
      {
        order: 1,
        instruction: '鶏もも肉の皮にフォークで穴をあけ、塩と片栗粉を薄くまぶす。',
        tip: '厚い部分に切り込みを入れると火の通りが均一になります。',
      },
      {
        order: 2,
        instruction: '油をひいたフライパンに皮目を下にして入れ、中弱火で押さえながら6分焼く。',
        tip: '動かさず脂を出すのがパリッと仕上げるコツ。',
      },
      {
        order: 3,
        instruction: '裏返して3分焼き、出てきた余分な脂をペーパーで拭き取る。',
        tip: '脂を拭いてからたれを入れると照りがきれいに絡みます。',
      },
      {
        order: 4,
        instruction: '合わせた「甘辛たれ」を加え、中火で煮詰めながら絡めて切り分ける。',
        tip: null,
      },
    ],
    source_url: 'https://www.instagram.com/reel/demo-teriyaki-chicken/',
    source_author: '@chef_magician',
    cover_image: null,
    is_generated_recipe: false,
    is_favorite: true,
    memo: '黒こしょうと白ごまを少し振るとおつまみにも最高。',
    status: 'ready',
    error_message: null,
    created_at: '2026-12-20T09:00:00Z',
    updated_at: '2026-12-27T11:30:00Z',
  },
  {
    id: 'demo-peperoncino',
    owner_id: 'demo-user',
    title: 'ワンパン濃厚ガーリックペペロンチーノ',
    summary: '別茹で不要のワンパン製法。パスタのでんぷんで自然に乳化するニンニク香る一皿。',
    servings: 1,
    cook_time_minutes: 12,
    tags: ['パスタ', 'ワンパン', '平日ランチ'],
    ingredients: [
      { name: 'スパゲッティ（1.6mm）', amount: 100, unit: 'g', note: '7分茹で', group: null },
      { name: 'にんにく', amount: 2, unit: 'かけ', note: 'みじん切り', group: null },
      { name: '鷹の爪', amount: 0.5, unit: '本', note: '種を除く', group: null },
      { name: 'オリーブオイル', amount: 2, unit: '大さじ', note: '仕上げ用に小さじ1残す', group: null },
      { name: '水', amount: 300, unit: 'ml', note: null, group: null },
      { name: '塩', amount: 0.5, unit: '小さじ', note: null, group: null },
      { name: 'パセリ', amount: null, unit: '適量', note: null, group: null },
    ],
    steps: [
      {
        order: 1,
        instruction: '冷たいフライパンに油・にんにく・鷹の爪を入れ、極弱火で香りを引き出す。',
        tip: '冷たい油から始めると焦がさず甘みが出ます。',
      },
      {
        order: 2,
        instruction: '水と塩を加えて沸かし、パスタを入れて表示時間どおり中火で茹でる。',
        tip: null,
      },
      {
        order: 3,
        instruction: '煮汁が大さじ2残る状態で火を止め、残りの油とパセリを加えて手早く乳化させる。',
        tip: '火を止めて大きく混ぜるとソースが白濁してよく絡みます。',
      },
    ],
    source_url: 'https://www.instagram.com/reel/demo-onepan-peperoncino/',
    source_author: '@pasta_lab_jp',
    cover_image: null,
    is_generated_recipe: true,
    is_favorite: false,
    memo: '',
    status: 'ready',
    error_message: null,
    created_at: '2026-12-22T12:00:00Z',
    updated_at: '2026-12-27T10:15:00Z',
  },
  {
    id: 'demo-oyakodon',
    owner_id: 'demo-user',
    title: '10分とろとろ親子丼',
    summary: '卵を2回に分けて入れるだけで半熟とろとろ。平日の夜に頼れる黄金比の親子丼。',
    servings: 2,
    cook_time_minutes: 10,
    tags: ['鶏肉', '丼もの', '時短', '定番'],
    ingredients: [
      { name: '鶏もも肉', amount: 200, unit: 'g', note: '一口大', group: '具材' },
      { name: '玉ねぎ', amount: 0.5, unit: '個', note: '薄切り', group: '具材' },
      { name: '卵', amount: 3, unit: '個', note: '軽く溶く', group: '具材' },
      { name: '温かいごはん', amount: 2, unit: '膳', note: null, group: '具材' },
      { name: 'だし汁', amount: 150, unit: 'ml', note: null, group: '割り下' },
      { name: '醤油', amount: 2, unit: '大さじ', note: null, group: '割り下' },
      { name: 'みりん', amount: 2, unit: '大さじ', note: null, group: '割り下' },
      { name: '砂糖', amount: 1, unit: '小さじ', note: null, group: '割り下' },
      { name: '三つ葉', amount: null, unit: 'お好みで', note: null, group: '仕上げ' },
    ],
    steps: [
      {
        order: 1,
        instruction: '割り下と玉ねぎを中火で沸かし、鶏肉を広げて3分煮る。',
        tip: null,
      },
      {
        order: 2,
        instruction: '溶き卵の2/3量を回し入れ、蓋をして中弱火で40秒加熱する。',
        tip: '卵は白身が少し残るくらい軽く混ぜるときれいに仕上がります。',
      },
      {
        order: 3,
        instruction: '残りの卵を入れて火を止め、蓋をして20秒蒸らしたらごはんにのせる。',
        tip: '余熱で半熟に仕上げるのがポイントです。',
      },
    ],
    source_url: 'https://www.instagram.com/p/demo-oyakodon/',
    source_author: '@gohan_everyday',
    cover_image: null,
    is_generated_recipe: false,
    is_favorite: true,
    memo: '玉ねぎを少し厚めに切ると食感が残って美味しい。',
    status: 'ready',
    error_message: null,
    created_at: '2026-12-23T18:30:00Z',
    updated_at: '2026-12-27T09:45:00Z',
  },
  {
    id: 'demo-nagaimo',
    owner_id: 'demo-user',
    title: 'カリカリ長芋ののり塩焼き',
    summary: '外はカリッ、中はホクホク。ごま油と青のりが香る、あと一品にぴったりの副菜。',
    servings: 2,
    cook_time_minutes: 8,
    tags: ['副菜', 'おつまみ', '時短'],
    ingredients: [
      { name: '長芋', amount: 250, unit: 'g', note: '1cm幅の半月切り', group: null },
      { name: '片栗粉', amount: 1.5, unit: '大さじ', note: null, group: null },
      { name: 'ごま油', amount: 1, unit: '大さじ', note: null, group: null },
      { name: '青のり', amount: 1, unit: '小さじ', note: null, group: null },
      { name: '塩', amount: 0.33, unit: '小さじ', note: null, group: null },
    ],
    steps: [
      {
        order: 1,
        instruction: '長芋を1cm幅に切り、ポリ袋で片栗粉をまぶす。',
        tip: '水にさらさないと衣が剥がれにくくなります。',
      },
      {
        order: 2,
        instruction: 'ごま油を熱したフライパンで両面こんがり4〜5分焼く。',
        tip: null,
      },
      {
        order: 3,
        instruction: '火を止めて青のりと塩をふり、全体に絡める。',
        tip: '熱いうちに振ると香りが立ちます。',
      },
    ],
    source_url: 'https://www.instagram.com/reel/demo-nagaimo-norishio/',
    source_author: '@otsumami_club',
    cover_image: null,
    is_generated_recipe: false,
    is_favorite: false,
    memo: '',
    status: 'ready',
    error_message: null,
    created_at: '2026-12-25T15:00:00Z',
    updated_at: '2026-12-26T21:10:00Z',
  },
  {
    id: 'demo-tomato-curry',
    owner_id: 'demo-user',
    title: 'じっくり煮込む無水トマトカレー',
    summary: 'トマトと玉ねぎの水分だけで作る濃厚カレー。動画から火加減と隠し味を補完中です。',
    servings: 4,
    cook_time_minutes: 35,
    tags: ['カレー', '作り置き', 'メイン'],
    ingredients: [
      { name: '鶏手羽元', amount: 8, unit: '本', note: '切り込みを入れる', group: '具材' },
      { name: '玉ねぎ', amount: 2, unit: '個', note: 'みじん切り', group: '具材' },
      { name: 'ホールトマト缶', amount: 1, unit: '缶', note: '400g', group: '具材' },
      { name: 'カレールウ', amount: 4, unit: 'かけ', note: null, group: '調味料' },
      { name: 'しょうが・にんにく', amount: 1, unit: '小さじ', note: '各おろし', group: '調味料' },
    ],
    steps: [
      {
        order: 1,
        instruction: '鍋に玉ねぎ、トマト缶、鶏手羽元、香味野菜の順に重ねて入れる。',
        tip: '水分の多い野菜を底にすると焦げ付きを防げます。',
      },
      {
        order: 2,
        instruction: '蓋をして弱火で25〜30分煮込み、火を止めてルウを溶かし5分煮る。',
        tip: '動画補完の完了後、隠し味メモが自動追記されます。',
      },
    ],
    source_url: 'https://www.instagram.com/reel/demo-musui-tomato-curry/',
    source_author: '@spice_kitchen_daily',
    cover_image: null,
    is_generated_recipe: true,
    is_favorite: false,
    memo: '',
    status: 'enriching',
    error_message: null,
    created_at: '2026-12-27T21:55:00Z',
    updated_at: '2026-12-27T21:58:00Z',
  },
];

export function createDemoRecipeFromIngest(payload: IngestRecipeRequest): Recipe {
  const now = new Date().toISOString();
  const caption = (payload.caption ?? '').trim();
  const lines = caption
    .split(/\r?\n/)
    .map((line) => line.trim())
    .filter(Boolean);

  const inferredTitle =
    lines[0]?.replace(/^[【\[\#「『\s]+|[】\]」』\s]+$/g, '').slice(0, 36) ||
    (payload.image_base64 ? '写真から取り込んだレシピ' : '新しい保存レシピ');

  const summary =
    lines.slice(1, 3).join(' ') ||
    'デモモードでローカル保存したレシピです。API接続時はGeminiが自動で材料・手順を整理します。';

  let author = payload.source_author?.trim() || null;
  if (!author && payload.source_url) {
    const match = payload.source_url.match(/instagram\.com\/([^/?#]+)/i);
    if (match && !['p', 'reel', 'reels', 'tv'].includes(match[1].toLowerCase())) {
      author = `@${match[1]}`;
    }
  }

  return {
    id: `local-${Date.now()}-${Math.random().toString(36).slice(2, 7)}`,
    owner_id: 'demo-user',
    title: inferredTitle,
    summary,
    servings: 2,
    cook_time_minutes: 15,
    tags: ['手動追加', 'デモ'],
    ingredients: [
      { name: 'メイン食材', amount: 200, unit: 'g', note: '仮登録', group: null },
      { name: '基本調味料', amount: 1, unit: '大さじ', note: null, group: null },
    ],
    steps: [
      {
        order: 1,
        instruction: caption || '取り込んだメモや写真をもとに調理します。',
        tip: 'オフラインデモで作成されました。',
      },
    ],
    source_url: payload.source_url?.trim() || null,
    source_author: author,
    cover_image: isSafeCoverImageUrl(payload.cover_image) ? payload.cover_image!.trim() : null,
    is_generated_recipe: true,
    is_favorite: false,
    memo: '',
    status: 'ready',
    error_message: null,
    created_at: now,
    updated_at: now,
  };
}
