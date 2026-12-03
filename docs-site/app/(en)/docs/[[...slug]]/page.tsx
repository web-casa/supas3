import {
  DocsPageView,
  docsMetadata,
  docsStaticParams,
} from "@/routes/docs-page";

type Props = { params: Promise<{ slug?: string[] }> };

export function generateStaticParams() {
  return docsStaticParams("en");
}

export function generateMetadata(props: Props) {
  return docsMetadata("en", props);
}

export default function Page(props: Props) {
  return <DocsPageView lang="en" params={props.params} />;
}
