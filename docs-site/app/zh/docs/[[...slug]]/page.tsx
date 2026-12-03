import {
  DocsPageView,
  docsMetadata,
  docsStaticParams,
} from "@/routes/docs-page";

type Props = { params: Promise<{ slug?: string[] }> };

export function generateStaticParams() {
  return docsStaticParams("zh");
}

export function generateMetadata(props: Props) {
  return docsMetadata("zh", props);
}

export default function Page(props: Props) {
  return <DocsPageView lang="zh" params={props.params} />;
}
