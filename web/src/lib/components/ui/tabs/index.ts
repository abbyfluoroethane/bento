import Trigger from "./tabs-trigger.svelte";
import Root from "./tabs.svelte";
import List, { tabsListVariants, type TabsListVariant } from "./tabs-list.svelte";

export {
	Root,
	List,
	Trigger,
	tabsListVariants,
	type TabsListVariant,
	//
	Root as Tabs,
	List as TabsList,
	Trigger as TabsTrigger,
};
