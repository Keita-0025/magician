export const MAX_COOK_TIME_MINUTES = 2_147_483_647;

export type RecipeStatus = 'processing' | 'enriching' | 'ready' | 'failed';

export interface Ingredient {
  name: string;
  amount: number | null;
  unit: string;
  note: string | null;
  group: string | null;
}

export interface RecipeStep {
  order: number;
  instruction: string;
  tip: string | null;
}

export interface Recipe {
  id: string;
  owner_id: string;
  title: string;
  summary: string;
  servings: number;
  cook_time_minutes: number | null;
  tags: string[];
  ingredients: Ingredient[];
  steps: RecipeStep[];
  source_url: string | null;
  source_author: string | null;
  cover_image: string | null;
  is_generated_recipe: boolean;
  is_favorite: boolean;
  memo: string;
  status: RecipeStatus;
  error_message: string | null;
  created_at: string;
  updated_at: string;
}

export interface RecipeListResponse {
  recipes: Recipe[];
  server_time: string;
}

export interface IngestRecipeRequest {
  caption?: string;
  source_url?: string;
  source_author?: string;
  image_base64?: string;
  image_mime_type?: string;
  media_url?: string;
  cover_image?: string;
}

export interface UpdateRecipeRequest {
  title?: string;
  summary?: string;
  servings?: number;
  cook_time_minutes?: number | null;
  tags?: string[];
  ingredients?: Ingredient[];
  steps?: RecipeStep[];
  is_favorite?: boolean;
  memo?: string;
  cover_image?: string | null;
}

export interface RecipeChecklistState {
  recipeId: string;
  checkedIngredients: number[];
  completedSteps: number[];
}

export interface FilterOptions {
  query: string;
  tag: string | null;
  favoritesOnly: boolean;
}

export interface TagCount {
  tag: string;
  count: number;
}
